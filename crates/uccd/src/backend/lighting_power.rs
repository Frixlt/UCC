// SPDX-License-Identifier: GPL-3.0-or-later

//! Keyboard RGB, Lightbar animation ticks, PowerPolicy/PowerDevices, and WakeupPolicy (`ISSUE-03`, `ISSUE-13`, `ISSUE-34`).

use super::{DbusSignalEvent, LiveUccdBackend};
use crate::lid::{parse_lid_policy_from_json, LidSourcePolicy, WakeupPolicy};
use serde_json::Value;

use super::MAX_CUSTOM_PROFILES as MAX_CUSTOM_KEYBOARD_PROFILES;

pub(super) type KeyboardRollbackSnapshot = (
    ucc_lighting::KeyboardHardwareSnapshot,
    Option<Vec<ucc_core::KeyboardBacklightState>>,
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum KeyboardRollbackOutcome {
    Restored,
    Superseded,
    Aborted,
    HardwareFailed,
}
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use ucc_config::UccSettings;
use ucc_core::{KeyboardBacklightState, PolicyDecision, ProfileState, UccProfile};
use ucc_hardware::{
    CoolerState, PlatformBackend, PlatformBackendKind, PlatformError, PowerDeviceController,
    RgbTarget, Sysfs,
};
#[cfg(not(windows))]
use ucc_lighting::HidrawDeviceTransport;
use ucc_lighting::{
    EcLidLogoHook, EcLightbarPowerHook, LightingError, LightingTransport, SysfsLedTransport,
    UniwillHidTransport,
};

/// Checks whether `tuxedo-drivers` / `ite_8291` sysfs LED class nodes are present under `sys_root`.
pub fn has_ite_sysfs_leds(sysfs: &dyn Sysfs, sys_root: &Path) -> bool {
    let leds_dir = sys_root.join("sys/class/leds");
    let has_kbd = sysfs.read_dir(&leds_dir).is_ok_and(|entries| {
        entries.iter().any(|entry| {
            entry.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                n.starts_with("rgb:kbd_backlight")
                    || n.starts_with("tuxedo::kbd_backlight")
                    || n.starts_with("ite_8291")
            })
        })
    });
    let has_lb = sysfs.exists(&leds_dir.join("rgb:lightbar/multi_intensity"))
        || sysfs.exists(&leds_dir.join("lightbar/multi_intensity"));
    has_kbd || has_lb
}

/// Selected lighting transport family (`M14` / `ADR-05`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LightingTransportKind {
    Hidraw,
    Sysfs,
}

/// Returns which lighting transport family will be selected for the given platform and sysfs tree.
pub fn lighting_transport_kind_for(
    backend_kind: PlatformBackendKind,
    sysfs: &dyn Sysfs,
    sys_root: &Path,
) -> LightingTransportKind {
    if matches!(
        backend_kind,
        PlatformBackendKind::Uwcc | PlatformBackendKind::WindowsWmi
    ) || (cfg!(windows) && matches!(backend_kind, PlatformBackendKind::Unsupported))
        || !has_ite_sysfs_leds(sysfs, sys_root)
    {
        LightingTransportKind::Hidraw
    } else {
        LightingTransportKind::Sysfs
    }
}

fn build_native_hid_lighting_transport(sys_root: &Path) -> UniwillHidTransport {
    #[cfg(windows)]
    {
        let _ = sys_root;
        let win_hid = Arc::new(ucc_lighting::WindowsHidTransport::new(Arc::new(
            ucc_lighting::LiveWinHidSysApi::new(),
        )));
        UniwillHidTransport::new(win_hid)
    }
    #[cfg(not(windows))]
    {
        UniwillHidTransport::new(Arc::new(HidrawDeviceTransport::with_roots(
            sys_root.join("sys/class/hidraw"),
            sys_root.join("dev"),
        )))
    }
}

/// Selects the lighting transport for keyboard backlight and front lightbar (`M14` / `ADR-05`).
///
/// Prefers direct USB HID ([`UniwillHidTransport`] over native `WindowsHidTransport` on Windows
/// or Linux `HidrawDeviceTransport`) when [`PlatformBackendKind::Uwcc`] or
/// [`PlatformBackendKind::WindowsWmi`] is active, or when `ite_8291` sysfs LED nodes are absent,
/// while preserving [`SysfsLedTransport`] when running on `tuxedo-drivers`.
pub fn select_lighting_transport(
    backend_kind: PlatformBackendKind,
    sysfs: &dyn Sysfs,
    sys_root: &Path,
) -> Arc<dyn LightingTransport> {
    match lighting_transport_kind_for(backend_kind, sysfs, sys_root) {
        LightingTransportKind::Hidraw => Arc::new(build_native_hid_lighting_transport(sys_root)),
        LightingTransportKind::Sysfs => Arc::new(SysfsLedTransport::default()),
    }
}

/// Selects the lighting transport and wires the EC Lightbar power rail hook (`0x0748`)
/// to `platform` when using direct USB HID (`M14.6` / `ADR-05`).
pub fn select_lighting_transport_with_platform(
    platform: &Arc<dyn PlatformBackend>,
    sysfs: &dyn Sysfs,
    sys_root: &Path,
) -> Arc<dyn LightingTransport> {
    if lighting_transport_kind_for(platform.kind(), sysfs, sys_root)
        == LightingTransportKind::Hidraw
    {
        let transport = build_native_hid_lighting_transport(sys_root);
        if matches!(
            platform.kind(),
            PlatformBackendKind::Uwcc | PlatformBackendKind::WindowsWmi
        ) {
            let platform_ref = Arc::clone(platform);
            let ec_power_hook: EcLightbarPowerHook =
                Arc::new(
                    move |enabled: bool| match platform_ref.set_lightbar_power(enabled) {
                        Ok(()) | Err(PlatformError::Unsupported(_)) => Ok(()),
                        Err(err) => Err(LightingError::WriteFailed(err.to_string())),
                    },
                );
            let mut transport = transport.with_ec_lightbar_power_hook(ec_power_hook);
            if platform.has_lid_logo_ec() {
                let logo_platform = Arc::clone(platform);
                let logo_hook: EcLidLogoHook = Arc::new(move |enabled, rgb, brightness| {
                    match logo_platform.set_lid_logo_ec(enabled, rgb.r, rgb.g, rgb.b, brightness) {
                        Ok(()) | Err(PlatformError::Unsupported(_)) => Ok(()),
                        Err(err) => Err(LightingError::WriteFailed(err.to_string())),
                    }
                });
                transport = transport.with_ec_lid_logo_hook(logo_hook);
            }
            Arc::new(transport)
        } else {
            Arc::new(transport)
        }
    } else {
        Arc::new(SysfsLedTransport::default())
    }
}

impl LiveUccdBackend {
    pub(super) fn discover_fn_lock_path(&self) -> Option<PathBuf> {
        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        {
            return None;
        }
        let base = self.sys_root.join("sys/devices/platform");
        for rel in [
            "tuxedo_keyboard/fn_lock",
            "uniwill/fn_lock",
            "clevo_acpi/fn_lock",
            "clevo_xsm_wmi/fn_lock",
        ] {
            let p = base.join(rel);
            if self.sysfs.exists(&p) {
                return Some(p);
            }
        }
        None
    }

    pub(super) fn lock_mutex<'a, T>(
        &self,
        m: &'a std::sync::Mutex<T>,
    ) -> std::sync::MutexGuard<'a, T> {
        m.lock().unwrap_or_else(|e| {
            tracing::error!("Mutex poisoned; recovering inner guard");
            e.into_inner()
        })
    }

    pub(super) fn read_rw<'a, T>(
        &self,
        rw: &'a std::sync::RwLock<T>,
    ) -> std::sync::RwLockReadGuard<'a, T> {
        rw.read().unwrap_or_else(|e| {
            tracing::error!("RwLock poisoned on read; recovering inner guard");
            e.into_inner()
        })
    }

    pub(super) fn write_rw<'a, T>(
        &self,
        rw: &'a std::sync::RwLock<T>,
    ) -> std::sync::RwLockWriteGuard<'a, T> {
        rw.write().unwrap_or_else(|e| {
            tracing::error!("RwLock poisoned on write; recovering inner guard");
            e.into_inner()
        })
    }

    /// Serializes read-modify-save-commit under `config_manager` lock (`M8-RECHECK-06`),
    /// returning `(Option<T>, needs_mark_journal_durability_unknown)` after dropping
    /// `config_manager` so callers holding outer locks (`hw_reconcile_lock` / `lightbar_ctrl`)
    /// can defer `facade.mark_journal_durability_unknown()` until all outer locks are released (`W7-04`).
    pub(super) fn update_settings_with_commit_deferred<T, F, C>(
        &self,
        mutate: F,
        on_commit: C,
    ) -> (Option<T>, bool)
    where
        F: FnOnce(&mut UccSettings) -> Option<T>,
        C: FnOnce(),
    {
        if self.write_aborted_by_shutdown() || self.is_tx_journal_blocked() {
            tracing::warn!("update_settings aborted by shutdown or journal durability block");
            return (None, false);
        }
        let mgr = self.lock_mutex(&self.config_manager);
        if self.write_aborted_by_shutdown() || self.is_tx_journal_blocked() {
            tracing::warn!("update_settings aborted by shutdown or journal durability block");
            return (None, false);
        }
        let mut candidate = self.read_rw(&self.settings).clone();
        let Some(outcome) = mutate(&mut candidate) else {
            return (None, false);
        };
        let changed = {
            let cur = self.read_rw(&self.settings);
            candidate != *cur
        };
        let mut durability_unknown = false;
        if changed {
            let save_res = match mgr.save(&candidate) {
                Ok(saved_path) if self.take_injected_settings_durability_uncertain() => {
                    Err(ucc_config::ConfigError::DurabilityUncertain {
                        path: saved_path,
                        source: std::io::Error::other(
                            "injected post-rename parent-dir fsync DurabilityUncertain",
                        ),
                    })
                }
                other => other,
            };
            if let Err(err) = save_res {
                if err.is_durability_uncertain() {
                    tracing::warn!(
                        "update_settings: ConfigManager::save durability uncertain after rename: {err}"
                    );
                    let tx_id = {
                        let mut cur = self.next_journal_tx_id.load(Ordering::Acquire);
                        loop {
                            let Some(next) =
                                (cur != u64::MAX).then(|| cur.checked_add(1)).flatten()
                            else {
                                tracing::warn!("TxJournal tx_id space exhausted; latching journal recovery blocked");
                                break None;
                            };
                            match self.next_journal_tx_id.compare_exchange_weak(
                                cur,
                                next,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            ) {
                                Ok(_) => break Some(cur),
                                Err(actual) => cur = actual,
                            }
                        }
                    };
                    if let Some(tx_id) = tx_id {
                        let entry = ucc_contracts::JournalEntry {
                            op_id: ucc_contracts::OpId(1),
                            resource: ucc_contracts::ResourceKey::new("settings:config"),
                            expected_resource_rev: self
                                .facade
                                .state_store()
                                .load()
                                .published_revision,
                            baseline_value: ucc_contracts::ResourceValue::Text(
                                "settings.json".to_string(),
                            ),
                            target_value: ucc_contracts::ResourceValue::Text(
                                "settings.json".to_string(),
                            ),
                            state: ucc_contracts::WriteState::OutcomeUnknown,
                        };
                        let mut io_state = self.lock_mutex(&self.tx_journal_io_lock);
                        if !io_state.1 {
                            if let Err(dir_err) = self.ensure_tx_journal_parent_dir() {
                                io_state.1 = false;
                                let parent_display = self
                                    .tx_journal
                                    .path()
                                    .parent()
                                    .map(|p| p.display().to_string())
                                    .unwrap_or_default();
                                tracing::warn!(
                                    path = %parent_display,
                                    error = %dir_err,
                                    "Cannot create TxJournal directory"
                                );
                            } else {
                                io_state.1 = true;
                            }
                        }
                        if io_state.1 {
                            if let Err(jerr) = self
                                .tx_journal
                                .append_durable_batch(tx_id, std::slice::from_ref(&entry))
                            {
                                io_state.1 = false;
                                tracing::warn!(
                                    tx_id,
                                    error = %jerr,
                                    "Failed to persist OutcomeUnknown TxJournal record for settings.json"
                                );
                            } else {
                                io_state.0 = io_state.0.saturating_add(1);
                            }
                        }
                        drop(io_state);
                    }
                    // W8-01: Latch the atomic fence immediately before `on_commit()` and
                    // `drop(mgr)` so no callback or concurrent writer observes an unblocked
                    // journal before the caller flushes `StateStore` outside outer locks.
                    self.facade.latch_journal_recovery_blocked();
                    durability_unknown = true;
                } else {
                    tracing::warn!("update_settings: ConfigManager::save failed: {err}");
                    return (None, false);
                }
            }
            self.has_persisted_config.store(true, Ordering::Release);
            *self.write_rw(&self.settings) = candidate;
        }
        on_commit();
        drop(mgr);
        (Some(outcome), durability_unknown)
    }

    /// Serializes read-modify-save-commit under `config_manager` lock (`M8-RECHECK-06`),
    /// ensuring concurrent callers never overwrite one another's changes and RAM never diverges from disk.
    /// Invokes `on_commit()` while still holding `config_manager` after a successful save
    /// or no-op (`candidate == current`).
    pub(super) fn update_settings_with_commit<T, F, C>(&self, mutate: F, on_commit: C) -> Option<T>
    where
        F: FnOnce(&mut UccSettings) -> Option<T>,
        C: FnOnce(),
    {
        let (outcome, durability_unknown) =
            self.update_settings_with_commit_deferred(mutate, on_commit);
        if durability_unknown {
            self.facade.mark_journal_durability_unknown();
        }
        outcome
    }

    /// Serializes read-modify-save-commit under `config_manager` lock (`M8-RECHECK-06`),
    /// ensuring concurrent callers never overwrite one another's changes and RAM never diverges from disk.
    pub(super) fn update_settings<R>(
        &self,
        mutate: impl FnOnce(&mut UccSettings) -> Option<R>,
    ) -> Option<R> {
        self.update_settings_with_commit(mutate, || {})
    }

    /// Persists a mutation to the currently active non-temporary profile in `settings.json`,
    /// optionally updating global `UccSettings` fields in the same atomic write.
    /// Variant of `persist_active_profile_and_settings` safe to call while holding
    /// `hw_reconcile_lock`. Returns `(persisted, durability_unknown)`; the caller must invoke
    /// `self.facade.mark_journal_durability_unknown()` after dropping `hw_reconcile_lock` when
    /// `durability_unknown` is `true`.
    pub(super) fn persist_active_profile_and_settings_deferred(
        &self,
        mutate_global: impl FnOnce(&mut UccSettings),
        mutate_profile: impl FnOnce(&mut UccProfile),
    ) -> (bool, bool) {
        let (res, durability_unknown) = self.update_settings_with_commit_deferred(
            |s| {
                if self.cooler_suspending.load(Ordering::SeqCst) || !self.allows_runtime_mutation()
                {
                    return None;
                }
                mutate_global(s);
                let is_temp = self.read_rw(&self.temp_profile_name).is_some();
                if !is_temp {
                    let active_id = self.read_rw(&self.active_profile).id.clone();
                    if let Some(prof) = s.profiles.get_mut(&active_id) {
                        mutate_profile(prof);
                    }
                }
                Some(())
            },
            || {},
        );
        (res.is_some(), durability_unknown)
    }

    pub(super) fn set_mode_reapply_pending(&self, pending: bool) {
        let mut notice = self.lock_mutex(&self.mode_reapply_notice_pending);
        self.mode_reapply_pending.store(pending, Ordering::SeqCst);
        if *notice != pending {
            *notice = pending;
            self.emit_signal(DbusSignalEvent::ModeReapplyPendingChanged { pending });
        }
    }

    pub(super) fn detect_physical_power_source_from_entries(
        sysfs: &Arc<dyn Sysfs>,
        entries: &[PathBuf],
    ) -> ProfileState {
        let mut saw_ac = false;
        let mut known_supply = false;
        let mut path_buf = PathBuf::new();
        for entry in entries {
            path_buf.clear();
            path_buf.push(entry);
            path_buf.push("type");
            let mut is_usb = false;
            let mut is_mains = false;
            let mut is_battery = false;
            let dir_name = entry
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if sysfs
                .read_with_str(&path_buf, &mut |kind_raw| {
                    let kind = kind_raw.trim();
                    is_usb = kind.starts_with("USB")
                        || dir_name.starts_with("ucsi")
                        || dir_name.starts_with("USB");
                    is_mains = kind == "Mains";
                    is_battery = kind == "Battery";
                })
                .is_err()
            {
                continue;
            }
            known_supply |= is_usb || is_mains || is_battery;
            if !(is_usb || is_mains) {
                continue;
            }

            path_buf.pop();
            path_buf.push("online");
            let mut online = false;
            let _ = sysfs.read_with_str(&path_buf, &mut |v| online = v.trim() == "1");
            if !online {
                continue;
            }
            if is_usb {
                return ProfileState::TypeC;
            }
            saw_ac = true;
        }
        if saw_ac {
            ProfileState::Ac
        } else if known_supply {
            ProfileState::Bat
        } else {
            ProfileState::Ac
        }
    }

    pub(super) fn detect_physical_power_source_for(
        sysfs: &Arc<dyn Sysfs>,
        sys_root: &Path,
    ) -> ProfileState {
        let ps_dir = sys_root.join("sys/class/power_supply");
        let Ok(entries) = sysfs.read_dir(&ps_dir) else {
            return ProfileState::Ac;
        };
        Self::detect_physical_power_source_from_entries(sysfs, &entries)
    }

    pub(super) fn read_power_supply_entries_cached_arc(&self) -> Option<Arc<[PathBuf]>> {
        const POWER_SUPPLY_DIR_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(5);
        let start_epoch = {
            let guard = self.lock_mutex(&self.power_supply_dir_cache);
            if let Some((cached_at, entries)) = guard.1.as_ref() {
                if self.clock.elapsed_since(*cached_at) < POWER_SUPPLY_DIR_CACHE_TTL {
                    return Some(Arc::clone(entries));
                }
            }
            guard.0
        };
        let sysfs_blocked = || {
            self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        };
        if sysfs_blocked() {
            return None;
        }
        let _op_guard = self.enter_worker_hw_op()?;
        if sysfs_blocked() {
            return None;
        }
        let ps_dir = self.sys_root.join("sys/class/power_supply");
        let entries: Arc<[PathBuf]> = self.sysfs.read_dir(&ps_dir).ok()?.into();
        let mut guard = self.lock_mutex(&self.power_supply_dir_cache);
        if guard.0 == start_epoch {
            guard.1 = Some((self.clock.now(), Arc::clone(&entries)));
        }
        Some(entries)
    }

    /// Reads `/sys/class/power_supply` directory entries with a 5-second TTL cache (`M15.9`).
    pub fn read_power_supply_entries_cached(&self) -> Option<Vec<PathBuf>> {
        self.read_power_supply_entries_cached_arc()
            .map(|entries| entries.to_vec())
    }

    pub(super) fn detect_physical_power_source(&self) -> ProfileState {
        let sysfs_blocked = || {
            self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        };
        if sysfs_blocked() {
            return *self.lock_mutex(&self.last_physical_power_source);
        }
        let Some(_op_guard) = self.enter_worker_hw_op() else {
            return *self.lock_mutex(&self.last_physical_power_source);
        };
        if sysfs_blocked() {
            return *self.lock_mutex(&self.last_physical_power_source);
        }
        let observed = if self.uses_real_sysfs_root() {
            match self.read_power_supply_entries_cached_arc() {
                Some(entries) => {
                    if sysfs_blocked() {
                        return *self.lock_mutex(&self.last_physical_power_source);
                    }
                    Self::detect_physical_power_source_from_entries(&self.sysfs, &entries)
                }
                None => {
                    if sysfs_blocked() {
                        return *self.lock_mutex(&self.last_physical_power_source);
                    }
                    ProfileState::Ac
                }
            }
        } else {
            Self::detect_physical_power_source_for(&self.sysfs, &self.sys_root)
        };
        if sysfs_blocked() {
            return *self.lock_mutex(&self.last_physical_power_source);
        }
        *self.lock_mutex(&self.last_physical_power_source) = observed;
        observed
    }

    pub(super) fn current_decision_state_for(
        &self,
        src: ProfileState,
    ) -> ucc_core::PolicyStateDecision {
        let wc = self.water_cooler_connected.load(Ordering::SeqCst);
        self.read_rw(&self.power_policy).evaluate_state(src, wc)
    }

    pub(super) fn current_decision_for(&self, src: ProfileState) -> PolicyDecision {
        let wc = self.water_cooler_connected.load(Ordering::SeqCst);
        self.read_rw(&self.power_policy).evaluate(src, wc)
    }

    pub(super) fn current_decision(&self) -> PolicyDecision {
        self.current_decision_for(self.detect_physical_power_source())
    }

    /// Parses either a flat `Vec<KeyboardBacklightState>` OR an object `{states, keyboardProfileId?, brightness?}` (`ISSUE-13`).
    pub(super) fn parse_keyboard_states_value(
        val: &Value,
    ) -> Option<(Vec<KeyboardBacklightState>, Option<String>)> {
        if let Some(arr) = val.as_array() {
            if arr.len() > 256 {
                return None;
            }
            let states: Vec<KeyboardBacklightState> =
                serde_json::from_value(Value::Array(arr.clone())).ok()?;
            return (!states.is_empty()).then_some((states, None));
        }
        let obj = val.as_object()?;
        let default_brightness = obj.get("brightness").and_then(|v| v.as_i64());
        let kb_profile_id = match obj.get("keyboardProfileId") {
            Some(v) => {
                let s = v.as_str()?.trim();
                if !ucc_dbus::is_valid_profile_label(s) {
                    return None;
                }
                (!s.is_empty()).then(|| s.to_string())
            }
            None => None,
        };
        let raw_states = obj.get("states")?.as_array()?;
        if raw_states.len() > 256 {
            return None;
        }
        let mut normalized_arr = Vec::with_capacity(raw_states.len());
        for entry in raw_states {
            let mut item = entry.as_object()?.clone();
            if !item.contains_key("brightness") {
                if let Some(b) = default_brightness {
                    item.insert("brightness".to_string(), Value::from(b));
                }
            }
            normalized_arr.push(Value::Object(item));
        }
        let states: Vec<KeyboardBacklightState> =
            serde_json::from_value(Value::Array(normalized_arr)).ok()?;
        (!states.is_empty()).then_some((states, kb_profile_id))
    }

    pub(super) fn parse_keyboard_states_payload(
        json_str: &str,
    ) -> Option<(Vec<KeyboardBacklightState>, Option<String>)> {
        let val: Value = serde_json::from_str(json_str).ok()?;
        Self::parse_keyboard_states_value(&val)
    }

    pub(super) fn profile_has_keyboard(profile: &UccProfile) -> bool {
        profile
            .selected_keyboard_profile
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
            || !profile.keyboard.keyboard_profile_id.trim().is_empty()
            || super::keyboard_brightness::profile_keyboard_brightness_pct(profile).is_some()
    }

    pub(super) fn snapshot_keyboard_rollback(&self) -> Option<KeyboardRollbackSnapshot> {
        if self.is_vendor_unsupported()
            || ucc_config::is_read_only_preview()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::HidLighting)
            || self.is_ec_poisoned()
        {
            return None;
        }
        let mut ctrl = self.lock_mutex(&self.keyboard_ctrl);
        let hw = ctrl.snapshot_hardware_state()?;
        let lid_saved = self.lock_mutex(&self.lid_saved_keyboard_states).clone();
        Some((hw, lid_saved))
    }

    pub(super) fn restore_keyboard_rollback(
        &self,
        snap: &KeyboardRollbackSnapshot,
        start_epoch: Option<u64>,
    ) -> bool {
        matches!(
            self.restore_keyboard_rollback_inner(snap, start_epoch, None),
            KeyboardRollbackOutcome::Restored
        )
    }

    pub(super) fn restore_keyboard_rollback_if_seq(
        &self,
        snap: KeyboardRollbackSnapshot,
        expected_seq: u64,
    ) -> KeyboardRollbackOutcome {
        self.restore_keyboard_rollback_inner(&snap, None, Some(expected_seq))
    }

    fn restore_keyboard_rollback_inner(
        &self,
        snap: &KeyboardRollbackSnapshot,
        start_epoch: Option<u64>,
        expected_seq: Option<u64>,
    ) -> KeyboardRollbackOutcome {
        let is_superseded = || {
            start_epoch.is_some_and(|e| self.profile_commit_epoch.load(Ordering::SeqCst) != e)
                || expected_seq
                    .is_some_and(|seq| self.kb_hw_writer_seq.load(Ordering::SeqCst) != seq)
        };
        if is_superseded() {
            return KeyboardRollbackOutcome::Superseded;
        }
        if self.rollback_aborted() {
            return KeyboardRollbackOutcome::Aborted;
        }
        if self.is_ec_poisoned() || self.is_hid_lighting_poisoned() {
            return KeyboardRollbackOutcome::HardwareFailed;
        }
        let blank_kb = self.effective_lid_lighting_policy().0;
        let (ok, blanked_under_lid) = {
            let mut ctrl = self.lock_mutex(&self.keyboard_ctrl);
            if is_superseded() {
                return KeyboardRollbackOutcome::Superseded;
            }
            if self.rollback_aborted() {
                return KeyboardRollbackOutcome::Aborted;
            }
            if self.is_ec_poisoned() || self.is_hid_lighting_poisoned() {
                return KeyboardRollbackOutcome::HardwareFailed;
            }
            self.apply_keyboard_rollback_locked(&mut ctrl, snap, blank_kb)
        };
        if ok && !blanked_under_lid {
            let mut lb = self.lock_mutex(&self.lightbar_ctrl);
            if !self.rollback_aborted()
                && !self.is_hid_lighting_poisoned()
                && !self.is_ec_poisoned()
            {
                lb.keyboard_changed();
            }
        }
        if ok {
            KeyboardRollbackOutcome::Restored
        } else {
            KeyboardRollbackOutcome::HardwareFailed
        }
    }

    fn apply_keyboard_rollback_locked(
        &self,
        ctrl: &mut ucc_lighting::KeyboardBacklightController,
        snap: &KeyboardRollbackSnapshot,
        blank_kb: bool,
    ) -> (bool, bool) {
        self.kb_write_seq.fetch_add(1, Ordering::SeqCst);
        let has_nonzero_brightness = snap.0.states.iter().any(|s| s.brightness > 0)
            || snap.0.brightness.is_some_and(|b| b > 0);
        let (ok, blanked_under_lid) = if self.is_lid_closed() && blank_kb && has_nonzero_brightness
        {
            let deferred_states = if !snap.0.states.is_empty() {
                Some(snap.0.states.clone())
            } else if snap.1.is_some() {
                snap.1.clone()
            } else {
                snap.0.brightness.filter(|&b| b > 0).map(|b| {
                    vec![ucc_core::KeyboardBacklightState {
                        brightness: b.min(u32::from(u8::MAX)) as u8,
                        red: 255,
                        green: 255,
                        blue: 255,
                    }]
                })
            };
            let ok = if let Some(ref states) = deferred_states {
                if !ctrl.is_available() {
                    let _ = ctrl.init();
                }
                let dark = Self::blanked_keyboard_states(states);
                ctrl.apply_states(&dark).is_ok()
            } else {
                true
            };
            if ok {
                *self.lock_mutex(&self.lid_saved_keyboard_states) = deferred_states;
            }
            (ok, true)
        } else if !(self.is_lid_closed() && blank_kb) && !has_nonzero_brightness && snap.1.is_some()
        {
            if !ctrl.is_available() {
                let _ = ctrl.init();
            }
            let ok = snap
                .1
                .as_deref()
                .is_none_or(|saved| ctrl.apply_states(saved).is_ok());
            if ok {
                *self.lock_mutex(&self.lid_saved_keyboard_states) = None;
            }
            (ok, false)
        } else {
            let ok = ctrl.restore_hardware_state(&snap.0).is_ok();
            if ok {
                *self.lock_mutex(&self.lid_saved_keyboard_states) = snap.1.clone();
            }
            (ok, self.is_lid_closed() && blank_kb)
        };
        self.kb_write_seq.fetch_add(1, Ordering::SeqCst);
        self.kb_hw_writer_seq.fetch_add(1, Ordering::SeqCst);
        (ok, blanked_under_lid)
    }

    pub(super) fn apply_profile_keyboard(
        &self,
        profile: &UccProfile,
        in_flight_tx_id: Option<u64>,
        allow_during_resume: bool,
    ) -> Result<(bool, Option<KeyboardRollbackSnapshot>), (bool, Option<KeyboardRollbackSnapshot>)>
    {
        self.apply_profile_keyboard_for_reconcile(
            profile,
            in_flight_tx_id,
            false,
            allow_during_resume,
        )
    }

    pub(super) fn apply_profile_keyboard_for_reconcile(
        &self,
        profile: &UccProfile,
        in_flight_tx_id: Option<u64>,
        allow_during_shutdown_rollback: bool,
        allow_during_resume: bool,
    ) -> Result<(bool, Option<KeyboardRollbackSnapshot>), (bool, Option<KeyboardRollbackSnapshot>)>
    {
        if self.is_vendor_unsupported() || ucc_config::is_read_only_preview() {
            return Ok((false, None));
        }
        let kb_id = profile
            .selected_keyboard_profile
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(profile.keyboard.keyboard_profile_id.trim());
        let brightness_pct = super::keyboard_brightness::profile_keyboard_brightness_pct(profile);
        if kb_id.is_empty() && brightness_pct.is_none() {
            return Ok((false, None));
        }
        let (linked_states, saved_states) = {
            let settings = self.read_rw(&self.settings);
            let linked = (!kb_id.is_empty())
                .then(|| {
                    settings.custom_keyboard_profiles.as_ref().and_then(|map| {
                        map.get(kb_id)
                            .or_else(|| map.values().find(|e| e.name.eq_ignore_ascii_case(kb_id)))
                            .and_then(|e| Self::parse_keyboard_states_value(&e.json))
                            .map(|(st, _)| st)
                    })
                })
                .flatten();
            (linked, settings.keyboard_backlight_states.clone())
        };
        if linked_states.is_none() && brightness_pct.is_none() {
            return Ok((false, None));
        }
        let (blank_kbd_on_lid_close, _) = self.effective_lid_lighting_policy_for(profile);
        let is_blocked = || {
            if allow_during_shutdown_rollback {
                self.rollback_aborted() || self.is_hid_lighting_poisoned() || self.is_ec_poisoned()
            } else {
                self.write_aborted_by_shutdown()
                    || self.is_ec_poisoned()
                    || self.is_hid_lighting_poisoned()
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || if allow_during_resume {
                        !self.allows_runtime_resume_reconcile()
                    } else {
                        !self.allows_runtime_mutation()
                    }
            }
        };
        let (captured_snap, blanked_under_lid, hw_res) = {
            let mut ctrl = self.lock_mutex(&self.keyboard_ctrl);
            if is_blocked() {
                return Err((false, None));
            }
            if !ctrl.is_available() {
                if let Err(err) = ctrl.init() {
                    if matches!(err, ucc_lighting::LightingError::Unavailable) {
                        return Ok((false, None));
                    }
                    tracing::warn!(
                        "Keyboard backlight init failed during profile reconcile: {err}"
                    );
                    return Err((false, None));
                }
            }
            if !ctrl.is_available() {
                return Ok((false, None));
            }
            let captured_snap = in_flight_tx_id
                .and_then(|tx_id| self.lookup_other_in_flight_kb(tx_id))
                .or_else(|| {
                    ctrl.snapshot_hardware_state().map(|hw| {
                        let lid_saved = self.lock_mutex(&self.lid_saved_keyboard_states).clone();
                        (hw, lid_saved)
                    })
                });
            let max_b = ctrl.capabilities().map_or(255, |c| c.max_brightness);
            let Some(states) = super::keyboard_brightness::resolve_effective_keyboard_states(
                linked_states,
                brightness_pct,
                max_b,
                captured_snap.as_ref(),
                saved_states.as_deref(),
            ) else {
                return Ok((false, None));
            };
            if let (Some(tx_id), Some(ref snap)) = (in_flight_tx_id, &captured_snap) {
                self.record_in_flight_kb_baseline(tx_id, snap);
            }
            let blanked_under_lid = self.is_lid_closed() && blank_kbd_on_lid_close;
            let target_states = if blanked_under_lid {
                Self::blanked_keyboard_states(&states)
            } else {
                states.clone()
            };
            self.kb_write_seq.fetch_add(1, Ordering::SeqCst);
            let hw_res = ctrl.apply_states(&target_states);
            if hw_res.is_ok() {
                if in_flight_tx_id.is_none() {
                    self.kb_settings_commit_seq.fetch_add(1, Ordering::SeqCst);
                }
                *self.lock_mutex(&self.lid_saved_keyboard_states) =
                    blanked_under_lid.then_some(states);
            }
            self.kb_write_seq.fetch_add(1, Ordering::SeqCst);
            self.kb_hw_writer_seq.fetch_add(1, Ordering::SeqCst);
            (captured_snap, blanked_under_lid, hw_res)
        };
        if hw_res.is_err() {
            return Err((true, captured_snap));
        }
        if !blanked_under_lid {
            let mut lb = self.lock_mutex(&self.lightbar_ctrl);
            if !is_blocked() {
                lb.keyboard_changed();
            }
        }
        Ok((true, captured_snap))
    }

    pub(super) fn current_lid_source_policy(&self) -> LidSourcePolicy {
        let pd_val = self.power_devices.settings();
        parse_lid_policy_from_json(&pd_val)
    }

    fn resolve_lid_lighting_options(
        &self,
        kbd_override: Option<bool>,
        wc_override: Option<bool>,
    ) -> (bool, bool) {
        if let (Some(kbd), Some(wc)) = (kbd_override, wc_override) {
            return (kbd, wc);
        }
        let fallback = self.current_lid_source_policy();
        (
            kbd_override.unwrap_or(fallback.turn_off_keyboard_backlight_on_lid_close),
            wc_override.unwrap_or(fallback.turn_off_water_cooler_led_on_lid_close),
        )
    }

    /// Returns `(turn_off_keyboard_backlight_on_lid_close, turn_off_water_cooler_led_on_lid_close)`
    /// checking per-profile `lid` overrides first and falling back to global `powerDevices.lid`.
    pub(super) fn effective_lid_lighting_policy_for(&self, profile: &UccProfile) -> (bool, bool) {
        let lid = profile.lid.as_ref();
        self.resolve_lid_lighting_options(
            lid.and_then(|l| l.turn_off_keyboard_backlight_on_lid_close),
            lid.and_then(|l| l.turn_off_water_cooler_led_on_lid_close),
        )
    }

    pub(super) fn effective_lid_lighting_policy(&self) -> (bool, bool) {
        let (kbd_override, wc_override) = {
            let active = self.read_rw(&self.active_profile);
            let lid = active.lid.as_ref();
            (
                lid.and_then(|l| l.turn_off_keyboard_backlight_on_lid_close),
                lid.and_then(|l| l.turn_off_water_cooler_led_on_lid_close),
            )
        };
        self.resolve_lid_lighting_options(kbd_override, wc_override)
    }

    pub(super) fn is_water_cooler_connected_now(&self) -> bool {
        self.water_cooler_connected.load(Ordering::SeqCst)
            || self.lock_mutex(&self.cooler_controller).state() == CoolerState::Connected
    }

    fn blanked_keyboard_states(states: &[KeyboardBacklightState]) -> Vec<KeyboardBacklightState> {
        states
            .iter()
            .cloned()
            .map(|mut s| {
                s.brightness = 0;
                s
            })
            .collect()
    }

    pub fn seed_initial_lid_state(&self, closed: bool) {
        {
            let _lid_pub_guard = self.lock_mutex(&self.lid_publish_lock);
            self.lid_closed.store(closed, Ordering::SeqCst);
            let _ = self
                .facade
                .display_controller()
                .set_lid_closed(self.is_lid_closed());
        }
        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || ucc_config::is_read_only_preview()
            || self.is_vendor_unsupported()
            || self.is_ec_poisoned()
            || self.is_hid_lighting_poisoned()
            || self.is_tx_journal_blocked()
            || !self.allows_runtime_mutation()
        {
            return;
        }
        let run_seed = || {
            let mut lb = self.lock_mutex(&self.lightbar_ctrl);
            if self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || ucc_config::is_read_only_preview()
                || self.is_vendor_unsupported()
                || self.is_ec_poisoned()
                || self.is_hid_lighting_poisoned()
                || self.is_tx_journal_blocked()
                || !self.allows_runtime_mutation()
            {
                self.set_lightbar_animating(false);
                return;
            }
            let effective_closed = self.publish_current_lid_state_to_display();
            if let Err(err) = lb.set_lid_closed(effective_closed) {
                tracing::warn!(
                    "Failed to sync initial lid state ({effective_closed}) to lightbar: {err}"
                );
            }
            self.set_lightbar_animating(lb.is_animating());
        };
        if self
            .run_arbited_write(
                ucc_daemon_core::HardwareDomain::HidLighting,
                ucc_daemon_core::ArbiterPriority::P2Interactive,
                || {
                    let Some(_op_guard) = self.enter_hardware_op() else {
                        self.set_lightbar_animating(false);
                        return;
                    };
                    run_seed();
                },
            )
            .is_none()
        {
            self.set_lightbar_animating(false);
        }
    }

    pub fn is_lid_closed(&self) -> bool {
        self.lid_closed.load(Ordering::SeqCst)
    }

    /// Atomically reads `lid_closed` and publishes it to `display_controller` under
    /// `lid_publish_lock` so concurrent `on_lid_state_changed` and resume cannot publish
    /// a stale lid state out of order (`R20-R5-02`).
    pub(super) fn publish_current_lid_state_to_display(&self) -> bool {
        let _lid_guard = self.lock_mutex(&self.lid_publish_lock);
        let closed = self.lid_closed.load(Ordering::SeqCst);
        let _ = self.facade.display_controller().set_lid_closed(closed);
        closed
    }

    /// Blanks keyboard backlight, lid logo, and optional water cooler LED in RAM on lid close (`M8.10`),
    /// restoring previous live states when reopened without mutating `settings.json`.
    /// Returns `true` when the lid state actually transitioned.
    pub fn on_lid_state_changed(&self, closed: bool) -> bool {
        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || ucc_config::is_read_only_preview()
            || self.is_vendor_unsupported()
        {
            let _lid_guard = self.lock_mutex(&self.lid_publish_lock);
            self.lid_closed.store(closed, Ordering::SeqCst);
            let _ = self.facade.display_controller().set_lid_closed(closed);
            return false;
        }
        let prev = {
            let _lid_guard = self.lock_mutex(&self.lid_publish_lock);
            let prev = self.lid_closed.swap(closed, Ordering::SeqCst);
            let _ = self.facade.display_controller().set_lid_closed(closed);
            prev
        };
        if prev == closed {
            return false;
        }
        tracing::info!(closed, "Lid state changed");
        if !closed {
            let src = self.detect_physical_power_source();
            let ac_online = matches!(src, ProfileState::Ac | ProfileState::TypeC);
            self.lock_mutex(&self.lid_controller).evaluate_lid_event(
                self.clock.now(),
                ac_online,
                false,
            );
        }
        if self.is_tx_journal_blocked() || !self.allows_runtime_mutation() {
            if !closed
                && !self.is_tx_journal_blocked()
                && !self.is_ec_poisoned()
                && !self.is_hid_lighting_poisoned()
                && !self.write_aborted_by_shutdown()
                && !self.cooler_suspending.load(Ordering::SeqCst)
            {
                let epoch = self.sleep_epoch.load(Ordering::SeqCst);
                self.schedule_lightbar_recovery(epoch, false, true);
                self.resume_deferred_lid_restore
                    .store(true, Ordering::SeqCst);
            } else if closed {
                self.clear_lightbar_lid_open_recovery();
                self.resume_deferred_lid_restore
                    .store(false, Ordering::SeqCst);
            }
            return true;
        }
        if !closed {
            let lid_lb_admitted = self
                .run_arbited_write(
                    ucc_daemon_core::HardwareDomain::HidLighting,
                    ucc_daemon_core::ArbiterPriority::P2Interactive,
                    || {
                        let Some(_op_guard) = self.enter_hardware_op() else {
                            return false;
                        };
                        let mut lb = self.lock_mutex(&self.lightbar_ctrl);
                        if self.write_aborted_by_shutdown()
                            || self.is_ec_poisoned()
                            || self.is_hid_lighting_poisoned()
                            || self.is_tx_journal_blocked()
                            || self.cooler_suspending.load(Ordering::SeqCst)
                            || !self.allows_runtime_mutation()
                        {
                            self.set_lightbar_animating(false);
                            if !self.write_aborted_by_shutdown()
                                && !self.is_ec_poisoned()
                                && !self.is_hid_lighting_poisoned()
                                && !self.is_tx_journal_blocked()
                                && !self.cooler_suspending.load(Ordering::SeqCst)
                            {
                                let epoch = self.sleep_epoch.load(Ordering::SeqCst);
                                self.schedule_lightbar_recovery(epoch, false, true);
                            }
                        } else if !self.is_lid_closed() {
                            let epoch = self.sleep_epoch.load(Ordering::SeqCst);
                            let current_commit_seq =
                                self.lightbar_commit_seq.load(Ordering::SeqCst);
                            let had_resume_pending = {
                                let st = self.lock_mutex(&self.lightbar_recovery);
                                st.is_pending()
                                    && st.needs_resume
                                    && st.sleep_epoch == epoch
                                    && st.commit_seq == current_commit_seq
                            };
                            let lid_res = lb.set_lid_closed(false);
                            if let Err(ref err) = lid_res {
                                tracing::warn!(
                                    "Failed to restore lid-logo lighting on lid open: {err}"
                                );
                            }
                            let resume_res = if had_resume_pending
                                && !ucc_config::is_read_only_preview()
                                && !self.is_vendor_unsupported()
                            {
                                let res = lb.on_resume();
                                if let Err(ref err) = res {
                                    tracing::warn!(
                                        "Failed to restore lightbar on lid open after resume: {err}"
                                    );
                                }
                                Some(res)
                            } else {
                                None
                            };
                            if matches!(resume_res, Some(Ok(()))) {
                                let mut st = self.lock_mutex(&self.lightbar_recovery);
                                if st.sleep_epoch == epoch && st.commit_seq == current_commit_seq {
                                    st.needs_resume = false;
                                }
                            }
                            let needs_lid_open = lid_res.is_err();
                            let needs_resume = matches!(resume_res, Some(Err(_)));
                            if self.sleep_epoch.load(Ordering::SeqCst) == epoch {
                                if needs_lid_open || needs_resume {
                                    self.replace_lightbar_recovery(
                                        epoch,
                                        current_commit_seq,
                                        needs_resume,
                                        needs_lid_open,
                                    );
                                } else {
                                    self.clear_lightbar_recovery_if_matches(
                                        epoch,
                                        current_commit_seq,
                                    );
                                }
                            }
                            self.set_lightbar_animating(lb.is_animating());
                        }
                        true
                    },
                )
                .unwrap_or(false);
            if !lid_lb_admitted {
                self.set_lightbar_animating(false);
                if !self.write_aborted_by_shutdown()
                    && !self.is_ec_poisoned()
                    && !self.is_hid_lighting_poisoned()
                    && !self.is_tx_journal_blocked()
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                    && !self.is_lid_closed()
                {
                    let epoch = self.sleep_epoch.load(Ordering::SeqCst);
                    self.schedule_lightbar_recovery(epoch, false, true);
                }
            }
            if self.keyboard_resume_pending.load(Ordering::SeqCst)
                && !ucc_config::is_read_only_preview()
                && !self.is_vendor_unsupported()
                && !self.write_aborted_by_shutdown()
                && !self.is_ec_poisoned()
                && !self.is_hid_lighting_poisoned()
                && !self.is_tx_journal_blocked()
                && !self.cooler_suspending.load(Ordering::SeqCst)
                && self.allows_runtime_mutation()
                && !self.is_lid_closed()
            {
                let _ = self.run_arbited_write(
                    ucc_daemon_core::HardwareDomain::HidLighting,
                    ucc_daemon_core::ArbiterPriority::P2Interactive,
                    || {
                        let Some(_op_guard) = self.enter_hardware_op() else {
                            return;
                        };
                        let mut kb = self.lock_mutex(&self.keyboard_ctrl);
                        if !self.write_aborted_by_shutdown()
                            && !self.is_ec_poisoned()
                            && !self.is_hid_lighting_poisoned()
                            && !self.is_tx_journal_blocked()
                            && !self.cooler_suspending.load(Ordering::SeqCst)
                            && self.allows_runtime_mutation()
                            && !self.is_lid_closed()
                            && self.keyboard_resume_pending.load(Ordering::SeqCst)
                        {
                            self.kb_write_seq.fetch_add(1, Ordering::SeqCst);
                            let kb_res = kb.on_resume();
                            self.kb_write_seq.fetch_add(1, Ordering::SeqCst);
                            match kb_res {
                                Ok(()) => {
                                    self.keyboard_resume_pending.store(false, Ordering::SeqCst);
                                }
                                Err(err) => {
                                    tracing::warn!(%err, "lid-open kb.on_resume failed; keeping keyboard_resume_pending armed");
                                }
                            }
                        }
                    },
                );
            }
            self.restore_lid_lighting();
            return true;
        }

        self.clear_lightbar_lid_open_recovery();
        self.blank_lid_lighting();
        true
    }

    /// Blanks lid-logo, keyboard backlight, and optional water cooler LED in RAM while `lid_closed == true`.
    pub(super) fn blank_lid_lighting(&self) {
        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || ucc_config::is_read_only_preview()
            || self.is_vendor_unsupported()
            || self.is_tx_journal_blocked()
            || !self.allows_runtime_mutation()
            || !self.is_lid_closed()
        {
            return;
        }
        if self
            .run_arbited_write(
                ucc_daemon_core::HardwareDomain::HidLighting,
                ucc_daemon_core::ArbiterPriority::P2Interactive,
                || {
                    let Some(_op_guard) = self.enter_hardware_op() else {
                        self.set_lightbar_animating(false);
                        return;
                    };
                    let mut lb = self.lock_mutex(&self.lightbar_ctrl);
                    if self.write_aborted_by_shutdown()
                        || self.is_ec_poisoned()
                        || self.is_hid_lighting_poisoned()
                        || self.is_tx_journal_blocked()
                        || self.cooler_suspending.load(Ordering::SeqCst)
                        || !self.allows_runtime_mutation()
                    {
                        self.set_lightbar_animating(false);
                    } else if self.is_lid_closed() {
                        if let Err(err) = lb.set_lid_closed(true) {
                            tracing::warn!("Failed to blank lid-logo lighting on lid close: {err}");
                        }
                        self.set_lightbar_animating(lb.is_animating());
                    }
                },
            )
            .is_none()
        {
            self.set_lightbar_animating(false);
        }

        let (blank_kbd_on_lid_close, blank_wc_led_on_lid_close) =
            self.effective_lid_lighting_policy();
        if blank_kbd_on_lid_close {
            let _ = self.run_arbited_write(
                ucc_daemon_core::HardwareDomain::HidLighting,
                ucc_daemon_core::ArbiterPriority::P2Interactive,
                || {
                    let Some(_op_guard) = self.enter_hardware_op() else {
                        return;
                    };
                    let mut ctrl = self.lock_mutex(&self.keyboard_ctrl);
                    if !self.write_aborted_by_shutdown()
                        && !self.is_ec_poisoned()
                        && !self.is_hid_lighting_poisoned()
                        && !self.is_tx_journal_blocked()
                        && !self.cooler_suspending.load(Ordering::SeqCst)
                        && self.allows_runtime_mutation()
                        && self.is_lid_closed()
                    {
                        if !ctrl.is_available() {
                            let _ = ctrl.init();
                        }
                        if ctrl.is_available() && ctrl.current_states().is_empty() {
                            ctrl.hydrate_from_hardware();
                        }
                        if ctrl.is_available() {
                            let current = ctrl.current_states().to_vec();
                            if !current.is_empty() && current.iter().any(|s| s.brightness > 0) {
                                let dark = Self::blanked_keyboard_states(&current);
                                self.kb_write_seq.fetch_add(1, Ordering::SeqCst);
                                let apply_res = ctrl.apply_states(&dark);
                                if let Err(err) = apply_res {
                                    tracing::warn!(
                                        "Failed to blank keyboard backlight on lid close: {err}"
                                    );
                                    *self.lock_mutex(&self.lid_saved_keyboard_states) = None;
                                } else {
                                    let mut saved =
                                        self.lock_mutex(&self.lid_saved_keyboard_states);
                                    if saved.is_none() {
                                        *saved = Some(current);
                                    }
                                    tracing::info!(
                                        zones = dark.len(),
                                        "Blanked keyboard backlight in RAM on lid close"
                                    );
                                }
                                self.kb_write_seq.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                    }
                },
            );
        }

        if blank_wc_led_on_lid_close && self.is_water_cooler_connected_now() {
            let _ = self.run_arbited_write(
                ucc_daemon_core::HardwareDomain::BleCooler,
                ucc_daemon_core::ArbiterPriority::P2Interactive,
                || {
                    let Some(_op_guard) = self.enter_hardware_op() else {
                        return;
                    };
                    let mut cooler = self.lock_mutex(&self.cooler_controller);
                    if !self.write_aborted_by_shutdown()
                        && !self.is_ble_cooler_poisoned()
                        && !self.is_tx_journal_blocked()
                        && !self.cooler_suspending.load(Ordering::SeqCst)
                        && self.allows_runtime_mutation()
                        && self.is_lid_closed()
                    {
                        let current_rgb = cooler.desired_rgb_target();
                        if current_rgb != RgbTarget::Off {
                            if let Err(err) = cooler.turn_off_led() {
                                tracing::warn!(
                                    "Failed to blank water cooler LED on lid close: {err}"
                                );
                                *self.lock_mutex(&self.lid_saved_wc_rgb) = None;
                            } else {
                                let mut saved = self.lock_mutex(&self.lid_saved_wc_rgb);
                                if saved.is_none() {
                                    *saved = Some(current_rgb);
                                }
                            }
                        }
                    }
                },
            );
        }
    }

    /// Returns `true` when `uccd` has a configured lid-close policy (either on the active profile
    /// or in `powerDevices.lid`) and should hold the systemd-logind `handle-lid-switch` inhibitor (`V2-P1-02`).
    pub fn should_inhibit_lid_switch(&self) -> bool {
        if self.is_vendor_unsupported()
            || ucc_config::is_read_only_preview()
            || self.shutting_down.load(Ordering::SeqCst)
        {
            return false;
        }
        let profile_override = {
            let active = self.read_rw(&self.active_profile);
            active
                .display
                .lid_close_action
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(crate::lid::LidSourceAction::parse)
                .is_some()
        };
        if profile_override {
            return true;
        }
        let pd_val = self.power_devices.settings();
        pd_val
            .get("lid")
            .and_then(|l| l.as_object())
            .is_some_and(|lid| {
                ["ac", "type_c", "bat"].iter().any(|k| {
                    lid.get(*k)
                        .and_then(|v| v.as_str())
                        .and_then(crate::lid::LidSourceAction::parse)
                        .is_some()
                })
            })
    }

    /// Evaluates the configured lid-close power action for the current power source (`N01`, `V2-P1-02`).
    /// Prefers `active_profile.display.lid_close_action` when present and non-empty, falling back
    /// to `powerDevices.lid.<source>`.
    pub fn evaluate_lid_close_action(&self) -> crate::lid::LidSourceAction {
        let now = self.clock.now();
        let src = self.detect_physical_power_source();
        let ac_online = matches!(src, ProfileState::Ac | ProfileState::TypeC);
        let mut policy = self.current_lid_source_policy();
        let profile_override = {
            let active = self.read_rw(&self.active_profile);
            active
                .display
                .lid_close_action
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(crate::lid::LidSourceAction::parse)
        };
        if let Some(action) = profile_override {
            policy.ac = action;
            policy.type_c = action;
            policy.bat = action;
        }
        let mut ctrl = self.lock_mutex(&self.lid_controller);
        let _ = ctrl.evaluate_lid_event(now, ac_online, true);
        ctrl.action_for_source(&policy, src.mode_name(), now, ac_online, true)
    }

    /// Restores keyboard backlight and water cooler LED previously blanked by lid close (`M8.10`).
    pub fn restore_lid_lighting(&self) {
        if self.shutting_down.load(Ordering::SeqCst)
            || self.cooler_suspending.load(Ordering::SeqCst)
            || ucc_config::is_read_only_preview()
            || self.is_vendor_unsupported()
            || self.is_tx_journal_blocked()
            || !self.allows_runtime_mutation()
        {
            return;
        }
        let _ = self.run_arbited_write(
            ucc_daemon_core::HardwareDomain::HidLighting,
            ucc_daemon_core::ArbiterPriority::P2Interactive,
            || {
                let Some(_op_guard) = self.try_enter_hardware_op() else {
                    return;
                };
                let mut lb = self.lock_mutex(&self.lightbar_ctrl);
                if !self.write_aborted_by_shutdown()
                    && !self.is_ec_poisoned()
                    && !self.is_hid_lighting_poisoned()
                    && !self.is_tx_journal_blocked()
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                    && self.allows_runtime_mutation()
                {
                    let lid_closed = self.is_lid_closed();
                    if let Err(err) = lb.set_lid_closed(lid_closed) {
                        tracing::warn!(%err, lid_closed, "restore_lid_lighting: lightbar set_lid_closed failed");
                        if !lid_closed {
                            let epoch = self.sleep_epoch.load(Ordering::SeqCst);
                            self.schedule_lightbar_recovery(epoch, false, true);
                            self.wake_lightbar_worker();
                        }
                    }
                    self.set_lightbar_animating(lb.is_animating());
                }
            },
        );
        let _ = self.run_arbited_write(
            ucc_daemon_core::HardwareDomain::HidLighting,
            ucc_daemon_core::ArbiterPriority::P2Interactive,
            || {
                let Some(_op_guard) = self.try_enter_hardware_op() else {
                    return;
                };
                let mut ctrl = self.lock_mutex(&self.keyboard_ctrl);
                if !self.write_aborted_by_shutdown()
                    && !self.is_ec_poisoned()
                    && !self.is_hid_lighting_poisoned()
                    && !self.is_tx_journal_blocked()
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                    && self.allows_runtime_mutation()
                    && !self.is_lid_closed()
                {
                    let saved_kbd = self.lock_mutex(&self.lid_saved_keyboard_states).clone();
                    if let Some(states) = saved_kbd {
                        if !ctrl.is_available() {
                            let _ = ctrl.init();
                        }
                        if ctrl.is_available() {
                            self.kb_write_seq.fetch_add(1, Ordering::SeqCst);
                            let apply_res = ctrl.apply_states(&states);
                            if let Err(err) = apply_res {
                                tracing::warn!(
                                    "Failed to restore keyboard backlight after lid open: {err}"
                                );
                            } else {
                                *self.lock_mutex(&self.lid_saved_keyboard_states) = None;
                                tracing::info!(
                                    zones = states.len(),
                                    "Restored keyboard backlight from RAM after lid open"
                                );
                            }
                            self.kb_write_seq.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                }
            },
        );
        let _ = self.run_arbited_write(
            ucc_daemon_core::HardwareDomain::BleCooler,
            ucc_daemon_core::ArbiterPriority::P2Interactive,
            || {
                let Some(_op_guard) = self.try_enter_hardware_op() else {
                    return;
                };
                let mut cooler = self.lock_mutex(&self.cooler_controller);
                if !self.write_aborted_by_shutdown()
                    && !self.is_ble_cooler_poisoned()
                    && !self.is_tx_journal_blocked()
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                    && self.allows_runtime_mutation()
                    && !self.is_lid_closed()
                {
                    let saved_wc = self.lock_mutex(&self.lid_saved_wc_rgb).take();
                    if let Some(saved_wc_rgb) = saved_wc {
                        match saved_wc_rgb {
                            RgbTarget::Color {
                                red,
                                green,
                                blue,
                                state,
                            } => {
                                // Always restore `desired_rgb` even if BLE is currently disconnected so
                                // `CoolerController::on_connected()` replays the saved color on reconnect (`TA-06`).
                                let _ = cooler.set_rgb(red, green, blue, state);
                            }
                            RgbTarget::Unset => {
                                // `TurnOffLed` was already sent over BLE on lid close, so merely clearing
                                // `desired_rgb` to `Unset` would leave the hardware LED dark. Enqueue an
                                // explicit default static white RGB command so the BLE loop wakes and
                                // restores illumination immediately.
                                let _ =
                                    cooler.set_rgb(255, 255, 255, ucc_hardware::RgbState::Static);
                            }
                            RgbTarget::Off => {}
                        }
                    }
                }
            },
        );
    }

    pub(super) fn set_keyboard_backlight_states_json_impl(
        &self,
        keyboard_backlight_states_json: &str,
    ) -> bool {
        let Some(_op_guard) = self.enter_hardware_op() else {
            tracing::warn!(
                shutting_down = self.shutting_down.load(Ordering::SeqCst),
                hardware_activation_pending =
                    self.hardware_activation_pending.load(Ordering::SeqCst),
                "set_keyboard_backlight_states_json rejected: enter_hardware_op returned None"
            );
            return false;
        };
        if keyboard_backlight_states_json.len() > 1024 * 1024 {
            tracing::warn!(
                len = keyboard_backlight_states_json.len(),
                "set_keyboard_backlight_states_json rejected: payload exceeds 1 MiB"
            );
            return false;
        }
        if let Ok(Value::Object(ref obj)) =
            serde_json::from_str::<Value>(keyboard_backlight_states_json)
        {
            if let Some(fx_val) = obj.get("hwEffect").filter(|_| !obj.contains_key("states")) {
                let Ok(spec) = ucc_lighting::HwEffectSpec::from_json(fx_val) else {
                    tracing::warn!(
                        "set_keyboard_backlight_states_json rejected: invalid hwEffect payload"
                    );
                    return false;
                };
                if self.write_aborted_by_shutdown() || self.is_tx_journal_blocked() {
                    return false;
                }
                let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
                if self.write_aborted_by_shutdown()
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || self.is_ec_poisoned()
                    || self.is_hid_lighting_poisoned()
                    || !self.allows_runtime_mutation()
                    || self.is_tx_journal_blocked()
                {
                    return false;
                }
                if self.is_vendor_unsupported() || ucc_config::is_read_only_preview() {
                    return true;
                }
                let (blank_kbd_on_lid_close, _) = self.effective_lid_lighting_policy();
                let mut ctrl = self.lock_mutex(&self.keyboard_ctrl);
                if self.write_aborted_by_shutdown()
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || self.is_ec_poisoned()
                    || self.is_hid_lighting_poisoned()
                    || !self.allows_runtime_mutation()
                    || self.is_tx_journal_blocked()
                {
                    return false;
                }
                if !ctrl.is_available() {
                    if let Err(err) = ctrl.init() {
                        tracing::warn!(
                            "set_keyboard_backlight_states_json (hwEffect): keyboard init failed: {err}"
                        );
                    }
                }
                let blanked_under_lid = self.is_lid_closed() && blank_kbd_on_lid_close;
                let mut effective_spec = spec;
                if blanked_under_lid {
                    effective_spec.brightness = 0;
                }
                self.kb_write_seq.fetch_add(1, Ordering::SeqCst);
                let res = ctrl.apply_effect(&effective_spec);
                self.kb_write_seq.fetch_add(1, Ordering::SeqCst);
                self.kb_hw_writer_seq.fetch_add(1, Ordering::SeqCst);
                drop(ctrl);
                if let Err(err) = res {
                    tracing::warn!(
                        "set_keyboard_backlight_states_json (hwEffect) rejected: ctrl.apply_effect failed: {err}"
                    );
                    return false;
                }
                let (persisted, durability_unknown) = self.update_settings_with_commit_deferred(
                    |s| {
                        s.extra
                            .insert("keyboardHwEffect".to_string(), spec.to_json());
                        Some(())
                    },
                    || {},
                );
                drop(_reconcile_guard);
                if durability_unknown {
                    self.facade.mark_journal_durability_unknown();
                }
                if persisted.is_none() {
                    tracing::warn!(
                        "set_keyboard_backlight_states_json (hwEffect) failed to persist settings"
                    );
                    return false;
                }
                return true;
            }
        }
        let Some((states, kb_profile_id)) =
            Self::parse_keyboard_states_payload(keyboard_backlight_states_json)
        else {
            tracing::warn!(
                "set_keyboard_backlight_states_json rejected: parse_keyboard_states_payload failed"
            );
            return false;
        };

        // Write to hardware BEFORE updating persistent settings (`ISSUE-13`).
        if self.write_aborted_by_shutdown() {
            tracing::warn!(
                "set_keyboard_backlight_states_json rejected: write_aborted_by_shutdown"
            );
            return false;
        }
        enum KbSettingsOutcome {
            Committed,
            Superseded,
        }

        if self.is_tx_journal_blocked() {
            return false;
        }
        let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_ec_poisoned()
            || self.is_hid_lighting_poisoned()
            || !self.allows_runtime_mutation()
            || self.is_tx_journal_blocked()
        {
            return false;
        }
        let passive_mode = self.is_vendor_unsupported();
        let (
            prev_kb,
            post_kb,
            blanked_under_lid,
            write_res,
            my_seq,
            my_settings_seq,
            rb_notify_lightbar,
            rb_degraded,
        ) = if passive_mode {
            (None, None, false, Ok(()), None, None, false, false)
        } else {
            let (blank_kbd_on_lid_close, _) = self.effective_lid_lighting_policy();
            let mut ctrl = self.lock_mutex(&self.keyboard_ctrl);
            if self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_ec_poisoned()
                || self.is_hid_lighting_poisoned()
                || !self.allows_runtime_mutation()
                || self.is_tx_journal_blocked()
            {
                return false;
            }
            if !ctrl.is_available() {
                if let Err(err) = ctrl.init() {
                    tracing::warn!(
                        "set_keyboard_backlight_states_json: keyboard init failed: {err}"
                    );
                }
            }
            let prev_kb = if ucc_config::is_read_only_preview() {
                None
            } else {
                self.lookup_other_in_flight_kb(0).or_else(|| {
                    ctrl.snapshot_hardware_state().map(|hw| {
                        let lid_saved = self.lock_mutex(&self.lid_saved_keyboard_states).clone();
                        (hw, lid_saved)
                    })
                })
            };
            let blanked_under_lid = self.is_lid_closed() && blank_kbd_on_lid_close;
            self.kb_write_seq.fetch_add(1, Ordering::SeqCst);
            let write_res = if blanked_under_lid {
                let dark = Self::blanked_keyboard_states(&states);
                ctrl.apply_states(&dark)
            } else {
                ctrl.apply_states(&states)
            };
            if write_res.is_ok() {
                let saved_lid = if blanked_under_lid {
                    *self.lock_mutex(&self.lid_saved_keyboard_states) = Some(states.clone());
                    Some(states.clone())
                } else {
                    *self.lock_mutex(&self.lid_saved_keyboard_states) = None;
                    None
                };
                let post_snap = if !ucc_config::is_read_only_preview() {
                    ctrl.snapshot_hardware_state().map(|hw| (hw, saved_lid))
                } else {
                    None
                };
                let my_settings_seq = Some(
                    self.kb_settings_commit_seq
                        .fetch_add(1, Ordering::SeqCst)
                        .wrapping_add(1),
                );
                self.kb_write_seq.fetch_add(1, Ordering::SeqCst);
                let my_writer_seq = self
                    .kb_hw_writer_seq
                    .fetch_add(1, Ordering::SeqCst)
                    .wrapping_add(1);
                (
                    prev_kb,
                    post_snap,
                    blanked_under_lid,
                    write_res,
                    Some(my_writer_seq),
                    my_settings_seq,
                    false,
                    false,
                )
            } else {
                let mut rb_notify_lightbar = false;
                let mut rb_degraded = false;
                if !self.shutdown_wait_expired.load(Ordering::SeqCst)
                    && !self.is_ec_poisoned()
                    && !self.is_hid_lighting_poisoned()
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                    && self.allows_runtime_mutation()
                {
                    if let Some(ref snap) = prev_kb {
                        let (rb_ok, rb_blanked) = self.apply_keyboard_rollback_locked(
                            &mut ctrl,
                            snap,
                            blank_kbd_on_lid_close,
                        );
                        rb_notify_lightbar = rb_ok && !rb_blanked;
                        if !rb_ok {
                            rb_degraded = true;
                        }
                    } else {
                        self.kb_write_seq.fetch_add(1, Ordering::SeqCst);
                        self.kb_hw_writer_seq.fetch_add(1, Ordering::SeqCst);
                    }
                } else {
                    if prev_kb.is_some()
                        && !ucc_config::is_read_only_preview()
                        && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                        && !self.cooler_suspending.load(Ordering::SeqCst)
                    {
                        rb_degraded = true;
                    }
                    self.kb_write_seq.fetch_add(1, Ordering::SeqCst);
                    self.kb_hw_writer_seq.fetch_add(1, Ordering::SeqCst);
                }
                (
                    prev_kb,
                    None,
                    blanked_under_lid,
                    write_res,
                    None,
                    None,
                    rb_notify_lightbar,
                    rb_degraded,
                )
            }
        };
        if let Err(err) = write_res {
            tracing::warn!(
                "set_keyboard_backlight_states_json rejected: ctrl.apply_states failed: {err}"
            );
            if rb_notify_lightbar {
                let mut lb = self.lock_mutex(&self.lightbar_ctrl);
                if !self.shutdown_wait_expired.load(Ordering::SeqCst)
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                    && !self.is_ec_poisoned()
                    && !self.is_hid_lighting_poisoned()
                    && self.allows_runtime_mutation()
                {
                    lb.keyboard_changed();
                }
            }
            drop(_reconcile_guard);
            if rb_degraded
                && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                && !self.cooler_suspending.load(Ordering::SeqCst)
            {
                tracing::warn!(
                    "set_keyboard_backlight_states_json immediate rollback failed or skipped due to EC poison; marking mode_reapply_pending and PartialDegraded"
                );
                self.set_mode_reapply_pending(true);
                self.facade.state_store().commit_transition(|st| {
                    st.applied.mode_reapply_pending = true;
                    if *st.transition_status != ucc_daemon_core::TransitionStatus::Unknown {
                        *st.transition_status = ucc_daemon_core::TransitionStatus::PartialDegraded;
                    }
                });
            }
            return false;
        }

        let is_superseded = || {
            my_settings_seq
                .is_some_and(|seq| self.kb_settings_commit_seq.load(Ordering::SeqCst) != seq)
        };

        let committed_active_id = std::cell::RefCell::new(None::<String>);
        let mut updated_profile: Option<UccProfile> = None;
        let (kb_commit_res, durability_unknown) = self.update_settings_with_commit_deferred(
            |s| {
                if is_superseded() {
                    return Some(KbSettingsOutcome::Superseded);
                }
                s.keyboard_backlight_states = Some(states.clone());
                s.extra.remove("keyboardHwEffect");
                let is_temp = self.read_rw(&self.temp_profile_name).is_some();
                let active_id = self.read_rw(&self.active_profile).id.clone();
                if !is_temp {
                    if let Some(prof) = s.profiles.get_mut(&active_id) {
                        if let Some(ref pid) = kb_profile_id {
                            prof.selected_keyboard_profile = Some(pid.clone());
                            prof.keyboard.keyboard_profile_id = pid.clone();
                        } else {
                            prof.selected_keyboard_profile = None;
                            prof.keyboard.keyboard_profile_id.clear();
                        }
                    }
                }
                *committed_active_id.borrow_mut() = Some(active_id.clone());
                Some(KbSettingsOutcome::Committed)
            },
            || {
                let active_id_guard = committed_active_id.borrow();
                let Some(ref active_id) = *active_id_guard else {
                    return;
                };
                if is_superseded() {
                    return;
                }
                let mut active = self.write_rw(&self.active_profile);
                if active.id == *active_id {
                    if let Some(ref pid) = kb_profile_id {
                        active.selected_keyboard_profile = Some(pid.clone());
                        active.keyboard.keyboard_profile_id = pid.clone();
                        updated_profile = Some(active.clone());
                    } else if active.selected_keyboard_profile.is_some()
                        || !active.keyboard.keyboard_profile_id.is_empty()
                    {
                        active.selected_keyboard_profile = None;
                        active.keyboard.keyboard_profile_id.clear();
                        updated_profile = Some(active.clone());
                    }
                }
                drop(active);
                if let Some(ref updated) = updated_profile {
                    self.sync_latest_committed_profile(updated);
                }
                if !passive_mode {
                    let mut latest = self.lock_mutex(&self.latest_committed_profile);
                    if !is_superseded() {
                        if let Some(ref mut rec) = *latest {
                            rec.hw_kb = post_kb.clone();
                        }
                    }
                }
            },
        );
        match kb_commit_res {
            Some(KbSettingsOutcome::Committed) => {
                if let Some(ref snap) = post_kb {
                    *self.lock_mutex(&self.last_direct_kb_snapshot) = Some(snap.clone());
                    for (_, existing) in self.lock_mutex(&self.in_flight_kb_baselines).iter_mut() {
                        *existing = snap.clone();
                    }
                } else if !passive_mode {
                    *self.lock_mutex(&self.last_direct_kb_snapshot) = None;
                    self.lock_mutex(&self.in_flight_kb_baselines).clear();
                }
                self.kb_direct_commit_seq.fetch_add(1, Ordering::SeqCst);
            }
            Some(KbSettingsOutcome::Superseded) => {
                drop(_reconcile_guard);
                if durability_unknown {
                    self.facade.mark_journal_durability_unknown();
                }
                return true;
            }
            None => {
                tracing::warn!(
                    "set_keyboard_backlight_states_json rejected: update_settings returned None"
                );
                let mut rollback_hw_failed = false;
                if let (Some(snap), Some(seq)) = (prev_kb, my_seq) {
                    match self.restore_keyboard_rollback_if_seq(snap.clone(), seq) {
                        KeyboardRollbackOutcome::Restored => {
                            for (_, existing) in
                                self.lock_mutex(&self.in_flight_kb_baselines).iter_mut()
                            {
                                *existing = snap.clone();
                            }
                            *self.lock_mutex(&self.last_direct_kb_snapshot) = Some(snap);
                            self.kb_direct_commit_seq.fetch_add(1, Ordering::SeqCst);
                        }
                        KeyboardRollbackOutcome::Superseded => {}
                        KeyboardRollbackOutcome::HardwareFailed
                        | KeyboardRollbackOutcome::Aborted => {
                            rollback_hw_failed = true;
                        }
                    }
                } else if !passive_mode && !ucc_config::is_read_only_preview() {
                    rollback_hw_failed = true;
                }
                drop(_reconcile_guard);
                if rollback_hw_failed
                    && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                {
                    tracing::warn!(
                        "set_keyboard_backlight_states_json rollback failed; marking mode_reapply_pending and PartialDegraded"
                    );
                    self.set_mode_reapply_pending(true);
                    self.facade.state_store().commit_transition(|st| {
                        st.applied.mode_reapply_pending = true;
                        if *st.transition_status != ucc_daemon_core::TransitionStatus::Unknown {
                            *st.transition_status =
                                ucc_daemon_core::TransitionStatus::PartialDegraded;
                        }
                    });
                }
                return false;
            }
        }
        let journal_blocked = durability_unknown || self.is_tx_journal_blocked();
        if !journal_blocked && !is_superseded() {
            if let Some(updated) = updated_profile {
                self.emit_profile_changed(&updated);
            }
        }
        drop(_reconcile_guard);
        if durability_unknown {
            self.facade.mark_journal_durability_unknown();
        }

        if journal_blocked || self.is_tx_journal_blocked() {
            return false;
        }
        if !passive_mode && !blanked_under_lid && !is_superseded() {
            let mut lb = self.lock_mutex(&self.lightbar_ctrl);
            if !self.write_aborted_by_shutdown()
                && !self.cooler_suspending.load(Ordering::SeqCst)
                && !self.is_ec_poisoned()
                && !self.is_hid_lighting_poisoned()
                && !self.is_tx_journal_blocked()
                && self.allows_runtime_mutation()
            {
                lb.keyboard_changed();
            }
        }
        if self.is_tx_journal_blocked() {
            return false;
        }
        true
    }

    pub(super) fn save_custom_keyboard_profile_impl(
        &self,
        id: &str,
        name: &str,
        json_str: &str,
    ) -> bool {
        let Some(_op_guard) = self.enter_hardware_op() else {
            return false;
        };
        if json_str.len() > 1024 * 1024 {
            return false;
        }
        let trimmed_id = id.trim();
        if trimmed_id.is_empty()
            || !ucc_dbus::is_valid_profile_label(trimmed_id)
            || !ucc_dbus::is_valid_profile_label(name.trim())
            || name.chars().any(char::is_control)
        {
            return false;
        }
        let Ok(parsed) = serde_json::from_str::<Value>(json_str) else {
            return false;
        };
        if let Some(obj) = parsed.as_object() {
            const ALLOWED_OBJ_KEYS: &[&str] = &["states", "keyboardProfileId", "brightness"];
            if !obj.keys().all(|k| ALLOWED_OBJ_KEYS.contains(&k.as_str())) {
                return false;
            }
        }
        let Some((states, kb_profile_id)) = Self::parse_keyboard_states_value(&parsed) else {
            return false;
        };
        let canonical_json = if let Some(pid) = kb_profile_id {
            serde_json::json!({
                "keyboardProfileId": pid,
                "states": states,
            })
        } else {
            let Ok(v) = serde_json::to_value(&states) else {
                return false;
            };
            v
        };
        let resolved_name = {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                trimmed_id.to_string()
            } else {
                trimmed.to_string()
            }
        };
        self.update_settings(|s| {
            if self.cooler_suspending.load(Ordering::SeqCst) || !self.allows_runtime_mutation() {
                return None;
            }
            let map = s
                .custom_keyboard_profiles
                .get_or_insert_with(std::collections::HashMap::new);
            if !map.contains_key(trimmed_id) && map.len() >= MAX_CUSTOM_KEYBOARD_PROFILES {
                tracing::warn!(
                    id = trimmed_id,
                    limit = MAX_CUSTOM_KEYBOARD_PROFILES,
                    "save_custom_keyboard_profile rejected: custom keyboard profile limit reached"
                );
                return None;
            }
            map.insert(
                trimmed_id.to_string(),
                ucc_config::CustomKeyboardProfile {
                    id: trimmed_id.to_string(),
                    name: resolved_name,
                    json: canonical_json,
                },
            );
            Some(())
        })
        .is_some()
            && !self.is_tx_journal_blocked()
    }

    fn apply_lightbar_settings_mut<T, F>(&self, mutate: F) -> Option<T>
    where
        F: FnOnce(
            &ucc_lighting::LightbarController,
            &mut ucc_lighting::LightbarSettings,
        ) -> Option<T>,
    {
        let _op_guard = self.enter_hardware_op()?;
        if self.write_aborted_by_shutdown() {
            return None;
        }
        // #58 / W-R3 P1-6..P1-8 / W5-01: Hold `lightbar_ctrl` across read-modify-merge,
        // hardware apply, and `update_settings` so concurrent front-lightbar, lid-logo, and
        // WMI toggle mutations serialize cleanly without TOCTOU lost updates.
        let mut rollback_failed = false;
        let mut durability_unknown = false;
        let Some(result) = ('apply: {
            let mut lb = self.lock_mutex(&self.lightbar_ctrl);
            if self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_ec_poisoned()
                || self.is_hid_lighting_poisoned()
                || !self.allows_runtime_mutation()
                || self.is_tx_journal_blocked()
            {
                return None;
            }
            let prev_cfg = lb.settings().clone();
            let mut merged_cfg = prev_cfg.clone();
            let out = mutate(&lb, &mut merged_cfg)?;
            let normalized_json = merged_cfg.to_json();
            let passive_mode = self.is_vendor_unsupported();
            if passive_mode {
                lb.seed_settings(&normalized_json);
                self.set_lightbar_animating(false);
            } else {
                let res = lb.configure(&normalized_json);
                if let Err(ref err) = res {
                    if !matches!(err, ucc_lighting::LightingError::Unavailable) {
                        if !self.shutdown_wait_expired.load(Ordering::SeqCst)
                            && !self.cooler_suspending.load(Ordering::SeqCst)
                            && !self.is_ec_poisoned()
                            && !self.is_hid_lighting_poisoned()
                            && self.allows_runtime_mutation()
                        {
                            let persisted_json = self.read_rw(&self.settings).lightbar.clone();
                            let rollback_json =
                                persisted_json.unwrap_or_else(|| prev_cfg.to_json());
                            if let Err(rb_err) = lb.configure(&rollback_json) {
                                if !matches!(rb_err, ucc_lighting::LightingError::Unavailable) {
                                    rollback_failed = true;
                                    lb.restore_config_preserving_error(prev_cfg);
                                    tracing::warn!(
                                        error = %rb_err,
                                        "Lightbar hardware rollback failed after partial configure error"
                                    );
                                }
                            }
                            self.set_lightbar_animating(
                                !rollback_failed
                                    && !self.write_aborted_by_shutdown()
                                    && lb.is_animating(),
                            );
                        } else {
                            if !self.shutdown_wait_expired.load(Ordering::SeqCst)
                                && !self.cooler_suspending.load(Ordering::SeqCst)
                            {
                                rollback_failed = true;
                            }
                            lb.restore_config_preserving_error(prev_cfg);
                            self.set_lightbar_animating(false);
                        }
                        break 'apply None;
                    }
                }
                self.set_lightbar_animating(lb.is_animating());
            }
            let mut my_seq = 0u64;
            let (persisted_opt, settings_durability_unknown) = self
                .update_settings_with_commit_deferred(
                    |s| {
                        s.lightbar = Some(normalized_json.clone());
                        Some(())
                    },
                    || {
                        my_seq = self
                            .lightbar_commit_seq
                            .fetch_add(1, Ordering::SeqCst)
                            .wrapping_add(1);
                        self.clear_lightbar_recovery();
                    },
                );
            durability_unknown = settings_durability_unknown;
            let persisted = persisted_opt.is_some();
            if !persisted {
                if !passive_mode
                    && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                    && !self.cooler_suspending.load(Ordering::SeqCst)
                    && !self.is_ec_poisoned()
                    && !self.is_hid_lighting_poisoned()
                    && self.allows_runtime_mutation()
                {
                    let persisted_json = self.read_rw(&self.settings).lightbar.clone();
                    let rollback_json = persisted_json.unwrap_or_else(|| prev_cfg.to_json());
                    if let Err(err) = lb.configure(&rollback_json) {
                        if !matches!(err, ucc_lighting::LightingError::Unavailable) {
                            rollback_failed = true;
                            lb.restore_config_preserving_error(prev_cfg);
                            tracing::warn!(
                                error = %err,
                                "Lightbar hardware rollback failed after settings persistence error"
                            );
                        }
                    }
                    self.set_lightbar_animating(
                        !rollback_failed && !self.write_aborted_by_shutdown() && lb.is_animating(),
                    );
                } else {
                    if !passive_mode
                        && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                        && !self.cooler_suspending.load(Ordering::SeqCst)
                    {
                        rollback_failed = true;
                    }
                    lb.restore_config_preserving_error(prev_cfg);
                    self.lightbar_animating.store(false, Ordering::SeqCst);
                }
                None
            } else if durability_unknown || self.is_tx_journal_blocked() {
                None
            } else {
                if self.lightbar_commit_seq.load(Ordering::SeqCst) == my_seq {
                    self.emit_signal(DbusSignalEvent::LightbarSettingsChanged {
                        json: lb.settings_json().to_string(),
                    });
                }
                Some(out)
            }
        }) else {
            if durability_unknown {
                self.facade.mark_journal_durability_unknown();
            }
            if rollback_failed
                && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                && !self.cooler_suspending.load(Ordering::SeqCst)
            {
                self.set_mode_reapply_pending(true);
                self.facade.state_store().commit_transition(|st| {
                    st.applied.mode_reapply_pending = true;
                    if *st.transition_status != ucc_daemon_core::TransitionStatus::Unknown {
                        *st.transition_status = ucc_daemon_core::TransitionStatus::PartialDegraded;
                    }
                });
            }
            return None;
        };
        Some(result)
    }

    pub(super) fn set_lightbar_settings_json_impl(&self, json_str: &str) -> bool {
        if json_str.len() > 1024 * 1024 {
            tracing::warn!(
                len = json_str.len(),
                "set_lightbar_settings_json rejected: payload exceeds 1 MiB"
            );
            return false;
        }
        let Ok(val) = serde_json::from_str::<Value>(json_str) else {
            return false;
        };
        let Some(incoming_obj) = val.as_object() else {
            return false;
        };
        let has_lid_logo = incoming_obj.contains_key("lid_logo");
        let has_front_fields = incoming_obj.contains_key("power_settings")
            || incoming_obj.contains_key("managed")
            || incoming_obj.contains_key("silent_mode")
            || incoming_obj.contains_key("welcome_anim");
        if !has_front_fields && !has_lid_logo {
            return false;
        }
        let is_logo_only = has_lid_logo && !has_front_fields;
        let is_front_only = has_front_fields && !has_lid_logo;
        self.apply_lightbar_settings_mut(|_, merged_cfg| {
            let merge_res = if has_front_fields && has_lid_logo {
                merged_cfg
                    .merge_front_from_json(&val)
                    .and_then(|()| merged_cfg.merge_lid_logo_from_json(&val))
            } else if is_logo_only {
                merged_cfg.merge_lid_logo_from_json(&val)
            } else if is_front_only {
                merged_cfg.merge_front_from_json(&val)
            } else {
                return None;
            };
            merge_res.ok()
        })
        .is_some()
    }

    pub(super) fn get_hardware_boot_lighting_json_impl(&self) -> String {
        let blocked = || {
            self.is_vendor_unsupported()
                || ucc_config::is_read_only_preview()
                || self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_ec_poisoned()
                || self.is_hid_lighting_poisoned()
        };
        let (kb_live, lb_live) = if blocked() {
            (None, None)
        } else if let Some(_op_guard) = self.enter_hardware_op() {
            if blocked() {
                (None, None)
            } else {
                self.run_arbited_write(
                    ucc_daemon_core::HardwareDomain::HidLighting,
                    ucc_daemon_core::ArbiterPriority::P2Interactive,
                    || {
                        if blocked() {
                            return (None, None);
                        }
                        let kb = self
                            .lock_mutex(&self.keyboard_ctrl)
                            .read_hw_effect()
                            .ok()
                            .flatten()
                            .map(|r| r.to_json());
                        let lb = self
                            .lock_mutex(&self.lightbar_ctrl)
                            .read_hw_effect()
                            .ok()
                            .flatten()
                            .map(|r| r.to_json());
                        (kb, lb)
                    },
                )
                .unwrap_or((None, None))
            }
        } else {
            (None, None)
        };
        let lb_ctrl = lb_live
            .as_ref()
            .and_then(|v| v.get("ctrl"))
            .and_then(Value::as_u64);
        let lightbar_live = if lb_ctrl == Some(0x22) {
            lb_live.clone()
        } else {
            None
        };
        let lid_logo_live = if lb_ctrl == Some(0x23) { lb_live } else { None };
        let saved = self.lock_mutex(&self.boot_lighting_saved).clone();
        serde_json::json!({
            "keyboard": {
                "live_0x88": kb_live,
                "saved": saved.get("keyboard").cloned().unwrap_or(Value::Null),
            },
            "lightbar": {
                "live_0x88": lightbar_live,
                "saved": saved.get("lightbar").cloned().unwrap_or(Value::Null),
            },
            "lid_logo": {
                "live_0x88": lid_logo_live,
                "saved": saved.get("lid_logo").cloned().unwrap_or(Value::Null),
            },
        })
        .to_string()
    }

    pub(super) fn save_hardware_boot_lighting_json_impl(&self, json_str: &str) -> bool {
        if json_str.len() > 1024 * 1024 {
            tracing::warn!(
                len = json_str.len(),
                "save_hardware_boot_lighting_json rejected: payload exceeds 1 MiB"
            );
            return false;
        }
        let Ok(val) = serde_json::from_str::<Value>(json_str) else {
            return false;
        };
        let Some(obj) = val.as_object() else {
            return false;
        };
        let Some(target) = obj.get("target").and_then(Value::as_str) else {
            return false;
        };
        if !matches!(target, "keyboard" | "lightbar" | "lid_logo") {
            return false;
        }
        let enabled = obj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let raw_timeout = obj.get("timeout").and_then(Value::as_u64).unwrap_or(4);
        let timeout = if enabled {
            raw_timeout.clamp(1, 30) as u8
        } else {
            raw_timeout.clamp(0, 30) as u8
        };
        let Some(hw_val) = obj.get("hw_effect").or_else(|| obj.get("hwEffect")) else {
            return false;
        };
        let Ok(spec) = ucc_lighting::HwEffectSpec::from_json(hw_val) else {
            return false;
        };
        let gates_blocked = || {
            self.is_vendor_unsupported()
                || ucc_config::is_read_only_preview()
                || self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_ec_poisoned()
                || self.is_hid_lighting_poisoned()
                || !self.allows_runtime_mutation()
                || self.is_tx_journal_blocked()
        };
        let Some(_op_guard) = self.enter_hardware_op() else {
            return false;
        };
        if gates_blocked() {
            return false;
        }
        let entry = serde_json::json!({
            "enabled": enabled,
            "timeout": timeout,
            "hw_effect": spec.to_json(),
        });
        let (write_res, durability_unknown, persisted_ok) = if target == "keyboard" {
            let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
            if gates_blocked() {
                return false;
            }
            let mut ctrl = self.lock_mutex(&self.keyboard_ctrl);
            if gates_blocked() {
                return false;
            }
            self.kb_write_seq.fetch_add(1, Ordering::SeqCst);
            let res = ctrl.save_boot_effect(enabled, timeout, &spec);
            self.kb_write_seq.fetch_add(1, Ordering::SeqCst);
            self.kb_hw_writer_seq.fetch_add(1, Ordering::SeqCst);
            drop(ctrl);
            if res.is_err() {
                (res, false, false)
            } else {
                let (persisted, dur_unknown) = self.update_settings_with_commit_deferred(
                    |s| {
                        let map = s
                            .extra
                            .entry("hardwareBootLighting".to_string())
                            .or_insert_with(|| Value::Object(serde_json::Map::new()));
                        if let Some(m) = map.as_object_mut() {
                            m.insert(target.to_string(), entry.clone());
                        } else {
                            let mut m = serde_json::Map::new();
                            m.insert(target.to_string(), entry.clone());
                            *map = Value::Object(m);
                        }
                        Some(())
                    },
                    || {
                        self.lock_mutex(&self.boot_lighting_saved)
                            .insert(target.to_string(), entry.clone());
                    },
                );
                (Ok(()), dur_unknown, persisted.is_some())
            }
        } else {
            let is_logo = target == "lid_logo";
            let mut ctrl = self.lock_mutex(&self.lightbar_ctrl);
            if gates_blocked() {
                return false;
            }
            let res = ctrl.save_boot_effect(is_logo, enabled, timeout, &spec);
            drop(ctrl);
            if res.is_err() {
                (res, false, false)
            } else {
                let (persisted, dur_unknown) = self.update_settings_with_commit_deferred(
                    |s| {
                        let map = s
                            .extra
                            .entry("hardwareBootLighting".to_string())
                            .or_insert_with(|| Value::Object(serde_json::Map::new()));
                        if let Some(m) = map.as_object_mut() {
                            m.insert(target.to_string(), entry.clone());
                        } else {
                            let mut m = serde_json::Map::new();
                            m.insert(target.to_string(), entry.clone());
                            *map = Value::Object(m);
                        }
                        Some(())
                    },
                    || {
                        self.lock_mutex(&self.boot_lighting_saved)
                            .insert(target.to_string(), entry.clone());
                    },
                );
                (Ok(()), dur_unknown, persisted.is_some())
            }
        };
        if durability_unknown {
            self.facade.mark_journal_durability_unknown();
        }
        if let Err(err) = write_res {
            tracing::warn!(target, error = %err, "save_hardware_boot_lighting_json failed");
            return false;
        }
        persisted_ok
    }

    /// Atomically toggles the chassis lightbar `enabled` flag for the active power mode under
    /// a single `lightbar_ctrl` lock acquisition while preserving `lid_logo` and all other fields (`W5-01`).
    pub(super) fn toggle_lightbar_for_current_mode_impl(&self) -> Option<(&'static str, bool)> {
        self.apply_lightbar_settings_mut(|lb, cfg| {
            let status = lb.status_json();
            let mode_key = match status.get("mode").and_then(|v| v.as_str()) {
                Some("type_c") => "type_c",
                Some("bat") => "bat",
                _ => "ac",
            };
            cfg.managed = true;
            let profile = match mode_key {
                "type_c" => &mut cfg.type_c,
                "bat" => &mut cfg.bat,
                _ => &mut cfg.ac,
            };
            profile.enabled = !profile.enabled;
            Some((mode_key, profile.enabled))
        })
    }

    pub fn is_lightbar_animating(&self) -> bool {
        !self.shutting_down.load(Ordering::SeqCst)
            && !ucc_config::is_read_only_preview()
            && self.lightbar_animating.load(Ordering::SeqCst)
    }

    /// Returns `true` when a bounded lightbar resume or lid-open recovery retry is pending for
    /// the current `(sleep_epoch, lightbar_commit_seq)` (`UCC-13`).
    pub fn has_pending_lightbar_recovery(&self) -> bool {
        if self.shutting_down.load(Ordering::SeqCst)
            || ucc_config::is_read_only_preview()
            || self.is_vendor_unsupported()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_ec_poisoned()
            || self.is_hid_lighting_poisoned()
            || self.is_tx_journal_blocked()
            || self.is_lid_closed()
            || !self.allows_runtime_mutation()
        {
            return false;
        }
        let epoch = self.sleep_epoch.load(Ordering::SeqCst);
        let commit_seq = self.lightbar_commit_seq.load(Ordering::SeqCst);
        let st = self.lock_mutex(&self.lightbar_recovery);
        st.is_pending() && st.sleep_epoch == epoch && st.commit_seq == commit_seq
    }

    /// Returns the remaining backoff duration before the next pending lightbar recovery retry,
    /// or `None` when no recovery retry is pending (`UCC-13`).
    pub(crate) fn lightbar_recovery_wait_duration(&self) -> Option<std::time::Duration> {
        if self.shutting_down.load(Ordering::SeqCst)
            || ucc_config::is_read_only_preview()
            || self.is_vendor_unsupported()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_ec_poisoned()
            || self.is_hid_lighting_poisoned()
            || self.is_tx_journal_blocked()
            || self.is_lid_closed()
        {
            return None;
        }
        let now = self.clock.now();
        let st = self.lock_mutex(&self.lightbar_recovery);
        let epoch = self.sleep_epoch.load(Ordering::SeqCst);
        let commit_seq = self.lightbar_commit_seq.load(Ordering::SeqCst);
        if !self.allows_runtime_mutation()
            || !st.is_pending()
            || st.sleep_epoch != epoch
            || st.commit_seq != commit_seq
        {
            return None;
        }
        Some(st.next_retry_at.map_or(std::time::Duration::ZERO, |due| {
            due.saturating_duration_since(now)
        }))
    }

    /// Advances an active lightbar animation and executes bounded resume/lid-open recovery retries
    /// deterministically on periodic daemon ticks (`M8-REVIEW-18`, `UCC-13`).
    pub fn tick_lightbar_animation(&self, started_at: &mut Option<std::time::Instant>) {
        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_ec_poisoned()
            || self.is_hid_lighting_poisoned()
            || self.is_vendor_unsupported()
            || self.is_tx_journal_blocked()
            || ucc_config::is_read_only_preview()
        {
            self.lightbar_animating.store(false, Ordering::SeqCst);
            *started_at = None;
            return;
        }
        if !self.allows_runtime_mutation() {
            // During LifecycleState::Resuming, keep `lightbar_animating` intact so the
            // lightbar worker resumes ticking once `mark_running()` completes.
            if self.facade.state_store().snapshot().observed.lifecycle
                != ucc_contracts::LifecycleState::Resuming
            {
                self.lightbar_animating.store(false, Ordering::SeqCst);
                *started_at = None;
            }
            return;
        }
        let _ = self.run_arbited_write(
            ucc_daemon_core::HardwareDomain::HidLighting,
            ucc_daemon_core::ArbiterPriority::P4Telemetry,
            || {
                let Some(_op_guard) = self.enter_hardware_op() else {
                    return;
                };
                self.tick_lightbar_animation_arbited(started_at);
            },
        );
    }

    fn tick_lightbar_animation_arbited(&self, started_at: &mut Option<std::time::Instant>) {
        let mut lb = self.lock_mutex(&self.lightbar_ctrl);
        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_ec_poisoned()
            || self.is_hid_lighting_poisoned()
            || self.is_vendor_unsupported()
            || self.is_tx_journal_blocked()
            || ucc_config::is_read_only_preview()
        {
            self.lightbar_animating.store(false, Ordering::SeqCst);
            *started_at = None;
            return;
        }
        if !self.allows_runtime_mutation() {
            if self.facade.state_store().snapshot().observed.lifecycle
                != ucc_contracts::LifecycleState::Resuming
            {
                self.lightbar_animating.store(false, Ordering::SeqCst);
                *started_at = None;
            }
            return;
        }
        let recovery_work = {
            let epoch = self.sleep_epoch.load(Ordering::SeqCst);
            let commit_seq = self.lightbar_commit_seq.load(Ordering::SeqCst);
            let now = self.clock.now();
            let mut st = self.lock_mutex(&self.lightbar_recovery);
            if st.needs_resume || st.needs_lid_open {
                if st.sleep_epoch != epoch || st.commit_seq != commit_seq {
                    st.clear();
                    None
                } else if !self.is_lid_closed()
                    && st.attempts < super::LIGHTBAR_RECOVERY_MAX_ATTEMPTS
                    && st.next_retry_at.is_none_or(|due| now >= due)
                {
                    Some((epoch, commit_seq, st.needs_resume, st.needs_lid_open))
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some((epoch, commit_seq, do_resume, do_lid_open)) = recovery_work {
            let lid_failed = if do_lid_open {
                match lb.set_lid_closed(false) {
                    Ok(()) => false,
                    Err(err) => {
                        tracing::warn!(%err, "Lightbar lid-open recovery retry failed");
                        true
                    }
                }
            } else {
                false
            };
            let resume_failed = if do_resume {
                match lb.on_resume() {
                    Ok(()) => false,
                    Err(err) => {
                        tracing::warn!(%err, "Lightbar resume recovery retry failed");
                        true
                    }
                }
            } else {
                false
            };
            let now = self.clock.now();
            let mut st = self.lock_mutex(&self.lightbar_recovery);
            let current_epoch = self.sleep_epoch.load(Ordering::SeqCst);
            let current_commit_seq = self.lightbar_commit_seq.load(Ordering::SeqCst);
            if current_epoch == epoch
                && current_commit_seq == commit_seq
                && st.sleep_epoch == epoch
                && st.commit_seq == commit_seq
            {
                if !lid_failed && !resume_failed {
                    st.clear();
                } else {
                    st.attempts = st.attempts.saturating_add(1);
                    if st.attempts >= super::LIGHTBAR_RECOVERY_MAX_ATTEMPTS {
                        tracing::warn!(
                            attempts = st.attempts,
                            "Lightbar recovery exhausted max retry attempts for current epoch"
                        );
                        st.needs_resume = false;
                        st.needs_lid_open = false;
                        st.next_retry_at = None;
                    } else {
                        st.needs_lid_open = lid_failed;
                        st.needs_resume = resume_failed;
                        let shift = u32::from(st.attempts.saturating_sub(1).min(5));
                        let backoff_ms = 50u64.saturating_mul(1u64 << shift);
                        st.next_retry_at = Some(now + std::time::Duration::from_millis(backoff_ms));
                    }
                }
            }
        }
        if lb.is_animating() {
            lb.tick_now();
            let still = lb.is_animating();
            self.lightbar_animating.store(still, Ordering::SeqCst);
            *started_at = still.then(|| self.clock.now());
        } else {
            self.lightbar_animating.store(false, Ordering::SeqCst);
            *started_at = None;
        }
    }

    /// Records a departed D-Bus connection and removes its in-memory power requests without
    /// running hardware reconciliation (for async callers that offload reconciliation).
    pub(crate) fn record_dbus_client_disconnected(&self, owner: &str) -> bool {
        if owner.is_empty() {
            return false;
        }
        if owner.starts_with(':') {
            let mut disconnected = self.lock_mutex(&self.disconnected_senders);
            disconnected.seq = disconnected.seq.saturating_add(1);
            let seq = disconnected.seq;
            for (_, in_flight_caller, flag) in &disconnected.in_flight_session_calls {
                if in_flight_caller == owner {
                    flag.store(true, Ordering::Release);
                }
            }
            if disconnected.seen.insert(owner.to_string(), seq).is_none() {
                disconnected.order.push_back(owner.to_string());
                if disconnected.order.len() > 1024 {
                    if let Some(oldest) = disconnected.order.pop_front() {
                        disconnected.seen.remove(&oldest);
                    }
                }
            }
        }
        let revoked_leases = self.facade.revoke_session_leases(owner) > 0;
        let mut policy = self.write_rw(&self.power_policy);
        {
            let mut expiries = self.lock_mutex(&self.power_request_expiries);
            expiries.retain(|(req_owner, _), _| req_owner != owner);
            let next = expiries.values().copied().min().unwrap_or(u64::MAX);
            self.next_power_request_expiry_ns
                .store(next, Ordering::Release);
        }
        let existed = policy.requests().keys().any(|(o, _)| o == owner);
        if existed {
            policy.remove_owner(owner);
        }
        existed || revoked_leases
    }

    /// Evicts any power requests owned by a departed D-Bus connection (`M8-REVIEW-19`).
    pub fn on_dbus_client_disconnected(&self, owner: &str) {
        if self.record_dbus_client_disconnected(owner) {
            if let Some(_op_guard) = self.enter_worker_hw_op() {
                self.reconcile_power_state(false);
                self.reconcile_expired_temp_profile_leases();
            }
        }
    }

    pub(super) fn apply_wakeup_policy_from_settings(&self, pd_val: &Value) {
        if self.is_vendor_unsupported()
            || ucc_config::is_read_only_preview()
            || self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
            || self.is_tx_journal_blocked()
            || !self.allows_runtime_resume_reconcile()
        {
            return;
        }
        if let Some(wake_only) = pd_val
            .get("lid")
            .and_then(|l| l.get("wakeOnlyLidAndKeyboard"))
            .and_then(|v| v.as_bool())
        {
            if wake_only {
                let policy = WakeupPolicy::with_sys_proc(
                    self.sys_root.join("sys"),
                    self.sys_root.join("proc"),
                );
                let res = policy.apply(true, self.sysfs.as_ref());
                if res.failed > 0 {
                    tracing::warn!(
                        enabled = res.enabled,
                        disabled = res.disabled,
                        failed = res.failed,
                        "failed to apply wakeup policy entries"
                    );
                }
            }
        }
    }

    pub(super) fn set_power_device_settings_json_impl(&self, json_str: &str) -> bool {
        let Some(_op_guard) = self.enter_hardware_op() else {
            return false;
        };
        if !self.allows_runtime_mutation() || self.cooler_suspending.load(Ordering::SeqCst) {
            return false;
        }
        if json_str.len() > 1024 * 1024 {
            tracing::warn!(
                len = json_str.len(),
                "set_power_device_settings_json rejected: payload exceeds 1 MiB"
            );
            return false;
        }
        let Ok(val) = serde_json::from_str::<Value>(json_str) else {
            return false;
        };
        if PowerDeviceController::validate(&val).is_err() {
            return false;
        }
        let mut set_ok = false;
        let mut committed_pd_rev = 0u64;
        let mut prev_settings_pd: Option<Value> = None;
        let prev_ctrl_pd = self.power_devices.settings();
        if self
            .update_settings_with_commit(
                |s| {
                    if self.cooler_suspending.load(Ordering::SeqCst)
                        || !self.allows_runtime_mutation()
                    {
                        return None;
                    }
                    prev_settings_pd = s.power_devices.clone();
                    s.power_devices = Some(val.clone());
                    Some(())
                },
                || {
                    if self.power_devices.set_settings(val.clone()).is_ok() {
                        set_ok = true;
                        committed_pd_rev = self.power_devices.revision();
                    }
                },
            )
            .is_none()
            || !set_ok
        {
            return false;
        }
        if self.is_tx_journal_blocked() {
            return false;
        }
        let mut dev_applied = true;
        if !self.is_vendor_unsupported() {
            if self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
                || !self.allows_runtime_mutation()
                || self.is_tx_journal_blocked()
            {
                dev_applied = false;
            } else if self.power_devices.revision() == committed_pd_rev {
                dev_applied = self
                    .run_arbited_write(
                        ucc_daemon_core::HardwareDomain::SysfsDevice,
                        ucc_daemon_core::ArbiterPriority::P2Interactive,
                        || {
                            let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
                            if !self.is_vendor_unsupported()
                                && !self.write_aborted_by_shutdown()
                                && !self.cooler_suspending.load(Ordering::SeqCst)
                                && !self.is_domain_poisoned(
                                    ucc_daemon_core::HardwareDomain::SysfsDevice,
                                )
                                && self.allows_runtime_mutation()
                                && !self.is_tx_journal_blocked()
                                && self.power_devices.revision() == committed_pd_rev
                            {
                                let effective_mode = self.current_decision().effective;
                                self.power_devices.apply(effective_mode.mode_name());
                                if self.power_devices.revision() == committed_pd_rev
                                    && self.current_decision().effective == effective_mode
                                {
                                    self.apply_wakeup_policy_from_settings(&val);
                                    let mut last_rev =
                                        self.lock_mutex(&self.last_power_device_revision);
                                    if self.power_devices.revision() == committed_pd_rev {
                                        *last_rev = Some(committed_pd_rev);
                                    }
                                }
                                true
                            } else {
                                false
                            }
                        },
                    )
                    .unwrap_or(false);
            }
        }
        let mut cpu_applied = true;
        if !self.is_vendor_unsupported() {
            if self.in_flight_profile_txs.load(Ordering::SeqCst) > 0
                || self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu)
                || !self.allows_runtime_mutation()
                || self.is_tx_journal_blocked()
            {
                cpu_applied = false;
            } else if self.power_devices.revision() == committed_pd_rev {
                cpu_applied = self
                    .run_arbited_write(
                        ucc_daemon_core::HardwareDomain::SysfsCpu,
                        ucc_daemon_core::ArbiterPriority::P2Interactive,
                        || {
                            let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
                            if !self.write_aborted_by_shutdown()
                                && !self.cooler_suspending.load(Ordering::SeqCst)
                                && !self
                                    .is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu)
                                && self.allows_runtime_mutation()
                                && !self.is_tx_journal_blocked()
                                && self.in_flight_profile_txs.load(Ordering::SeqCst) == 0
                            {
                                if self.power_devices.revision() != committed_pd_rev {
                                    // Superseded by a newer revision; no reapply needed for this one.
                                    return true;
                                }
                                let active = self.read_rw(&self.active_profile).clone();
                                let locked_mode = self.current_decision().effective;
                                match self.apply_cpu_settings(&active) {
                                    Ok(res) if res.fully_applied => {
                                        *self.lock_mutex(&self.cpu_policy_applied_rev) =
                                            Some(locked_mode);
                                        true
                                    }
                                    _ => {
                                        *self.lock_mutex(&self.cpu_policy_applied_rev) = None;
                                        false
                                    }
                                }
                            } else {
                                false
                            }
                        },
                    )
                    .unwrap_or(false);
                self.flush_pending_facade_partial_degraded();
            }
        }
        if self.is_tx_journal_blocked() {
            return false;
        }
        if !dev_applied && !cpu_applied {
            let rolled_back = self
                .update_settings_with_commit(
                    |s| {
                        if self.power_devices.revision() == committed_pd_rev
                            && s.power_devices.as_ref() == Some(&val)
                        {
                            s.power_devices = prev_settings_pd.clone();
                            Some(())
                        } else {
                            None
                        }
                    },
                    || {
                        let _ = self.power_devices.set_settings(prev_ctrl_pd.clone());
                    },
                )
                .is_some();
            if !rolled_back {
                self.set_mode_reapply_pending(true);
            }
        } else if !dev_applied || !cpu_applied {
            self.set_mode_reapply_pending(true);
        }
        self.emit_signal(DbusSignalEvent::PowerDeviceStatusChanged {
            json: self.power_devices.status().to_string(),
        });
        dev_applied || cpu_applied
    }

    pub(super) fn scan_power_devices_impl(&self) -> bool {
        let Some(_op_guard) = self.enter_hardware_op() else {
            return false;
        };
        if !self.allows_runtime_mutation()
            || self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
        {
            return false;
        }
        let scanned = self.power_devices.scan();
        if PowerDeviceController::validate(&scanned).is_err() {
            return false;
        }
        let merged_to_commit: std::cell::RefCell<Option<serde_json::Value>> =
            std::cell::RefCell::new(None);
        if self
            .update_settings_with_commit(
                |s| {
                    if self.cooler_suspending.load(Ordering::SeqCst)
                        || !self.allows_runtime_mutation()
                    {
                        return None;
                    }
                    let candidate = match s.power_devices.as_ref() {
                        Some(existing) if existing.is_object() => {
                            let mut merged = existing.clone();
                            if let Some(scanned_devs) =
                                scanned.get("devices").and_then(|d| d.as_array())
                            {
                                let entry = merged.as_object_mut().map(|obj| {
                                    obj.entry("devices".to_string())
                                        .or_insert_with(|| serde_json::Value::Array(Vec::new()))
                                });
                                if let Some(serde_json::Value::Array(existing_devs)) = entry {
                                    let known_paths: std::collections::HashSet<String> =
                                        existing_devs
                                            .iter()
                                            .filter_map(|d| {
                                                d.get("path")
                                                    .and_then(|p| p.as_str())
                                                    .map(str::to_string)
                                            })
                                            .collect();
                                    for dev in scanned_devs {
                                        if let Some(path) = dev.get("path").and_then(|p| p.as_str())
                                        {
                                            if !known_paths.contains(path) {
                                                existing_devs.push(dev.clone());
                                            }
                                        }
                                    }
                                }
                            }
                            merged
                        }
                        _ => scanned.clone(),
                    };
                    if PowerDeviceController::validate(&candidate).is_err() {
                        return None;
                    }
                    s.power_devices = Some(candidate.clone());
                    *merged_to_commit.borrow_mut() = Some(candidate);
                    Some(())
                },
                || {
                    if let Some(merged) = merged_to_commit.borrow_mut().take() {
                        let _ = self.power_devices.set_settings(merged);
                    }
                },
            )
            .is_none()
        {
            return false;
        }
        if self.is_tx_journal_blocked() {
            return false;
        }
        self.emit_signal(DbusSignalEvent::PowerDeviceStatusChanged {
            json: self.power_devices.status().to_string(),
        });
        self.notify_power_event();
        true
    }
}
