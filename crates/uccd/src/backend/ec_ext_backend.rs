// SPDX-License-Identifier: GPL-3.0-or-later
//! `LiveUccdBackend` wiring for [`ucc_hardware::EcExtendedFeatures`], EC startup handshake,
//! resume / WMI `0x00AB` volatile state re-apply, and `cpu_load_l2` telemetry sampling.

#![forbid(unsafe_code)]

use super::cpu_load_l2::{read_cpu_l2_cache_map, read_proc_stat_text, CpuLoadSampler};
use super::dbus_impl::{ARBITER_WRITE_TIMEOUT, IN_ARBITED_WRITE};
use super::LiveUccdBackend;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, OnceLock, RwLock,
};
use ucc_contracts::OwnershipState;
use ucc_daemon_core::{ArbiterPriority, HardwareDomain, HardwareHealth, TransitionStatus};
use ucc_dbus::ec_ext_dbus::{
    parse_lightbar_battery_patch, parse_storage_drain_command, StorageDrainCommand,
};
use ucc_hardware::{EcExtendedFeatures, PlatformBackend, PlatformError, TypeCPowerPriority};
const TYPE_C_POWER_PRIORITY_KEY: &str = "type_c_power_priority";
type L2CacheKey = (PathBuf, Vec<u32>);
static CPU_L2_CACHE_MAP: OnceLock<RwLock<BTreeMap<L2CacheKey, BTreeMap<u32, u32>>>> =
    OnceLock::new();

fn parse_type_c_power_priority(raw: &str) -> Option<TypeCPowerPriority> {
    match raw.trim() {
        "charging" => Some(TypeCPowerPriority::Charging),
        "performance" => Some(TypeCPowerPriority::Performance),
        _ => None,
    }
}
struct ReentrancyGuard(Option<(HardwareDomain, Option<u64>)>);
impl Drop for ReentrancyGuard {
    fn drop(&mut self) {
        IN_ARBITED_WRITE.with(|slot| slot.set(self.0));
    }
}
enum ArbitedPreCheck {
    Reentered,
    Denied,
    ExecuteFree(Option<(HardwareDomain, Option<u64>)>),
    ExecuteSync(Option<(HardwareDomain, Option<u64>)>),
}

impl LiveUccdBackend {
    fn is_runtime_fenced(&self) -> bool {
        self.thermal_watchdog_fenced.load(Ordering::SeqCst)
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.write_aborted_by_shutdown()
    }
    pub(super) fn enter_ec_ext_read(&self) -> Option<super::HardwareOpGuard> {
        if self.is_ec_poisoned()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.write_aborted_by_shutdown()
        {
            return None;
        }
        self.enter_worker_hw_op()
    }
    fn is_arbited_epoch_admitted(&self, epoch: Option<u64>) -> bool {
        if self.is_runtime_fenced() {
            return false;
        }
        match epoch {
            Some(ep) if self.was_hardware_activated() => {
                self.facade.allows_claimed_runtime_mutation() == Some(ep)
            }
            Some(ep) => {
                matches!(self.facade.arbiter().ownership_and_epoch(), (OwnershipState::Claimed(_), c) if c == ep)
                    && !self.facade.arbiter().p0_latch_active()
                    && self.facade.allows_mutation()
            }
            None => !self.was_hardware_activated() && self.facade.allows_mutation(),
        }
    }
    fn arbited_pre_check(&self, dom: HardwareDomain) -> ArbitedPreCheck {
        let prev = IN_ARBITED_WRITE.with(std::cell::Cell::get);
        if self.is_runtime_fenced()
            || self.facade.arbiter().domain_health(dom) == HardwareHealth::Poisoned
        {
            return ArbitedPreCheck::Denied;
        }
        if let Some((active, epoch)) = prev {
            if active == dom {
                return if self.is_arbited_epoch_admitted(epoch) {
                    ArbitedPreCheck::Reentered
                } else {
                    ArbitedPreCheck::Denied
                };
            }
        }
        if !self.was_hardware_activated()
            && matches!(self.facade.arbiter().ownership(), OwnershipState::Free)
        {
            ArbitedPreCheck::ExecuteFree(prev)
        } else {
            ArbitedPreCheck::ExecuteSync(prev)
        }
    }

    fn exec_with_bus_guard<T>(
        &self,
        dom: HardwareDomain,
        ep: Option<u64>,
        prev: Option<(HardwareDomain, Option<u64>)>,
        admitted: impl FnOnce(&Self) -> bool,
        op: impl FnOnce() -> T,
    ) -> Option<T> {
        let already_holds_bus = prev.is_some_and(|(outer_dom, _)| {
            ucc_daemon_core::arbiter::PhysicalConflictSet::conflicts_with(outer_dom, dom)
        });
        let _bus = if already_holds_bus {
            None
        } else {
            Some(
                self.facade
                    .arbiter()
                    .try_lock_physical_bus_for(dom, ARBITER_WRITE_TIMEOUT)?,
            )
        };
        if !admitted(self) || self.facade.arbiter().domain_health(dom) == HardwareHealth::Poisoned {
            return None;
        }
        IN_ARBITED_WRITE.with(|s| s.set(Some((dom, ep))));
        let _g = ReentrancyGuard(prev);
        Some(op())
    }

    /// Admits and executes a synchronous hardware mutation through `HardwareArbiter` while
    /// holding the [`ucc_daemon_core::PhysicalBusGuard`] (and `caller_in_flight` token) for the
    /// entire duration of `op()`.
    pub(super) fn run_arbited_write<T>(
        &self,
        domain: HardwareDomain,
        priority: ArbiterPriority,
        op: impl FnOnce() -> T,
    ) -> Option<T> {
        let (prev, ep) = match self.arbited_pre_check(domain) {
            ArbitedPreCheck::Reentered => return Some(op()),
            ArbitedPreCheck::Denied => return None,
            ArbitedPreCheck::ExecuteFree(p) => (p, None),
            ArbitedPreCheck::ExecuteSync(p) => {
                // If this thread already holds a conflicting physical bus lock (e.g. outer `Ec`
                // calling inner `SysfsDevice`), dispatching `execute_sync` to another worker
                // thread would self-deadlock on the bus mutex. Reuse the thread's bus lock and
                // validate admission against the outer epoch on-thread instead.
                if let Some((outer_dom, outer_ep)) = p {
                    if ucc_daemon_core::arbiter::PhysicalConflictSet::conflicts_with(
                        outer_dom, domain,
                    ) {
                        return self.exec_with_bus_guard(
                            domain,
                            outer_ep,
                            p,
                            |this| this.is_arbited_epoch_admitted(outer_ep),
                            op,
                        );
                    }
                }
                let ep = self
                    .facade
                    .arbiter()
                    .execute_sync(domain, priority, None, ARBITER_WRITE_TIMEOUT, |t| {
                        (!t.is_cancelled()).then(|| t.issued_epoch())
                    })
                    .ok()??;
                (p, Some(ep))
            }
        };
        self.exec_with_bus_guard(
            domain,
            ep,
            prev,
            |this| this.is_arbited_epoch_admitted(ep),
            op,
        )
    }

    pub(super) fn run_arbited_write_owned<T: Send + 'static>(
        &self,
        domain: HardwareDomain,
        priority: ArbiterPriority,
        op: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        let prev = match self.arbited_pre_check(domain) {
            ArbitedPreCheck::Reentered => return Some(op()),
            ArbitedPreCheck::Denied => return None,
            ArbitedPreCheck::ExecuteFree(prev) => prev,
            ArbitedPreCheck::ExecuteSync(p) => {
                // If this thread already holds a conflicting physical bus lock, executing on a
                // worker thread would self-deadlock on the bus mutex. Run on-thread while
                // validating admission against the outer epoch instead.
                if let Some((outer_dom, outer_ep)) = p {
                    if ucc_daemon_core::arbiter::PhysicalConflictSet::conflicts_with(
                        outer_dom, domain,
                    ) {
                        return self.exec_with_bus_guard(
                            domain,
                            outer_ep,
                            p,
                            |this| this.is_arbited_epoch_admitted(outer_ep),
                            op,
                        );
                    }
                }
                let (wf, cs, sd, se, arb) = (
                    Arc::clone(&self.thermal_watchdog_fenced),
                    Arc::clone(&self.cooler_suspending),
                    Arc::clone(&self.shutting_down),
                    Arc::clone(&self.shutdown_wait_expired),
                    Arc::clone(self.facade.arbiter()),
                );
                return self
                    .facade
                    .arbiter()
                    .execute_sync(domain, priority, None, ARBITER_WRITE_TIMEOUT, move |t| {
                        if t.is_cancelled()
                            || wf.load(Ordering::SeqCst)
                            || cs.load(Ordering::SeqCst)
                            || sd.load(Ordering::SeqCst)
                            || se.load(Ordering::SeqCst)
                            || arb.domain_health(domain) == HardwareHealth::Poisoned
                        {
                            return None;
                        }
                        let p = IN_ARBITED_WRITE.with(std::cell::Cell::get);
                        IN_ARBITED_WRITE.with(|s| s.set(Some((domain, Some(t.issued_epoch())))));
                        let _g = ReentrancyGuard(p);
                        Some(op())
                    })
                    .ok()
                    .flatten();
            }
        };
        self.exec_with_bus_guard(domain, None, prev, Self::is_free_admitted, op)
    }
    fn is_free_admitted(&self) -> bool {
        self.is_arbited_epoch_admitted(None)
    }
    fn hydrate_type_c_priority(&self, prio: TypeCPowerPriority) {
        self.lock_mutex(&self.desired_type_c_priority)
            .get_or_insert(prio);
    }
    fn run_ec_ext_write(
        &self,
        priority: ArbiterPriority,
        op: impl FnOnce(Arc<dyn PlatformBackend>) -> bool + Send + 'static,
    ) -> bool {
        if self.is_ec_poisoned() {
            return false;
        }
        let Some(_g) = self.enter_worker_hw_op() else {
            return false;
        };
        let platform = Arc::clone(&self.platform);
        self.run_arbited_write_owned(HardwareDomain::Ec, priority, move || op(platform))
            .unwrap_or(false)
    }
    pub(super) fn run_ec_ext_op(
        &self,
        priority: ArbiterPriority,
        op: impl FnOnce(&dyn EcExtendedFeatures) -> bool + Send + 'static,
    ) -> bool {
        if self.platform.ec_extended().is_none() {
            return false;
        }
        self.run_ec_ext_write(priority, move |p| p.ec_extended().is_some_and(op))
    }

    /// Best-effort EC activation handshake called during daemon startup.
    pub(super) fn activate_ec_handshake_best_effort(&self) {
        if self.is_ec_poisoned() {
            tracing::warn!("Skipping EC activation handshake because EC domain is poisoned");
            return;
        }
        if self.platform.ec_extended().is_none() {
            tracing::debug!(
                "Platform backend does not expose EcExtendedFeatures; skipping handshake"
            );
            return;
        }
        let platform = Arc::clone(&self.platform);
        let desired = Arc::clone(&self.desired_type_c_priority);
        let settings = Arc::clone(&self.settings);
        let (wf, cs, sd, se, arb) = (
            Arc::clone(&self.thermal_watchdog_fenced),
            Arc::clone(&self.cooler_suspending),
            Arc::clone(&self.shutting_down),
            Arc::clone(&self.shutdown_wait_expired),
            Arc::clone(self.facade.arbiter()),
        );
        let res = self
            .run_arbited_write_owned(
                HardwareDomain::Ec,
                ArbiterPriority::P1ProfileTx,
                move || {
                    let ec = platform.ec_extended()?;
                    let res = ec.activate_ec_handshake(true);
                    if res.is_ok()
                        && arb.domain_health(HardwareDomain::Ec) != HardwareHealth::Poisoned
                        && !wf.load(Ordering::SeqCst)
                        && !cs.load(Ordering::SeqCst)
                        && !sd.load(Ordering::SeqCst)
                        && !se.load(Ordering::SeqCst)
                    {
                        let persisted_prio = settings
                            .read()
                            .unwrap_or_else(|e| e.into_inner())
                            .extra
                            .get(TYPE_C_POWER_PRIORITY_KEY)
                            .and_then(|v| v.as_str())
                            .and_then(parse_type_c_power_priority);
                        if let Some(prio) =
                            persisted_prio.or_else(|| ec.read_type_c_power_priority().ok())
                        {
                            desired
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get_or_insert(prio);
                        }
                    }
                    Some(res)
                },
            )
            .flatten();
        match res {
            Some(Ok(activated)) => tracing::info!(activated, "EC activation handshake completed"),
            Some(Err(PlatformError::Unsupported(reason))) => {
                tracing::debug!(reason, "EC handshake unsupported")
            }
            Some(Err(err)) => {
                tracing::warn!(%err, "EC activation handshake failed (continuing startup)")
            }
            None => tracing::warn!("EC activation handshake skipped by HardwareArbiter"),
        }
    }

    /// Best-effort re-apply of volatile EC state after resume or WMI `0x00AB`.
    pub(super) fn reapply_volatile_ec_state_best_effort(&self) {
        if self.is_ec_poisoned() || self.platform.ec_extended().is_none() {
            return;
        }
        let Some(_g) = self.enter_worker_hw_op() else {
            return;
        };
        let (platform, settings, desired_prio) = (
            Arc::clone(&self.platform),
            Arc::clone(&self.settings),
            Arc::clone(&self.desired_type_c_priority),
        );
        let res = self
            .run_arbited_write_owned(
                HardwareDomain::Ec,
                ArbiterPriority::P1ProfileTx,
                move || {
                    let ec = platform.ec_extended()?;
                    let s = settings.read().unwrap_or_else(|e| e.into_inner());
                    let p = s
                        .charging_profile
                        .as_deref()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(ToOwned::to_owned);
                    let end = s.charge_end_threshold.filter(|&v| (20..=100).contains(&v));
                    let persisted_prio = s
                        .extra
                        .get(TYPE_C_POWER_PRIORITY_KEY)
                        .and_then(|v| v.as_str())
                        .and_then(parse_type_c_power_priority);
                    drop(s);
                    let prio = {
                        let mut guard = desired_prio.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(current) = *guard {
                            Some(current)
                        } else if let Some(saved) = persisted_prio {
                            *guard = Some(saved);
                            Some(saved)
                        } else {
                            None
                        }
                    };
                    Some(ec.reapply_volatile_ec_state(p.as_deref(), end, prio))
                },
            )
            .flatten();
        match res {
            Some(Ok(())) => {
                tracing::debug!("Volatile EC state re-applied after resume/adapter event")
            }
            Some(Err(PlatformError::Unsupported(msg))) => {
                tracing::debug!(reason = msg, "Volatile EC state re-apply unsupported")
            }
            Some(Err(err)) => tracing::warn!(%err, "Failed to re-apply volatile EC state"),
            None => tracing::debug!("Volatile EC state re-apply skipped by HardwareArbiter"),
        }
    }

    /// Samples `/proc/stat` delta CPU load and caches L2 topology keyed by `(sys_root, online_ids)`.
    pub(super) fn sample_cpu_load_l2_json(&self) -> String {
        let Ok(text) = read_proc_stat_text() else {
            return "{}".to_string();
        };
        let curr = CpuLoadSampler::parse_proc_stat(&text);
        let online_ids: Vec<u32> = curr.cores.keys().copied().collect();
        let sample = self
            .lock_mutex(&self.cpu_load_sampler)
            .sample_snapshot(curr);
        let key = (self.sys_root.clone(), online_ids);
        let cache = CPU_L2_CACHE_MAP.get_or_init(|| RwLock::new(BTreeMap::new()));
        let cached = cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned();
        let l2_map = cached.unwrap_or_else(|| {
            let fresh = read_cpu_l2_cache_map(&self.sys_root.join("sys/devices/system/cpu"));
            if !fresh.is_empty() {
                cache
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(key, fresh.clone());
            }
            fresh
        });
        json!({ "avg_percent": sample.avg_percent, "cores": sample.cores, "l2_cache_map": l2_map })
            .to_string()
    }

    fn read_type_c_prio_str(&self, ec: &dyn EcExtendedFeatures) -> Option<&'static str> {
        ec.read_type_c_power_priority().ok().map(|p| {
            self.hydrate_type_c_priority(p);
            match p {
                TypeCPowerPriority::Charging => "charging",
                TypeCPowerPriority::Performance => "performance",
            }
        })
    }

    pub(super) fn ec_ext_status_json_impl(&self) -> String {
        let Some(_g) = self.enter_ec_ext_read() else {
            return json!({ "supported": false }).to_string();
        };
        let Some(ec) = self.platform.ec_extended() else {
            return json!({ "supported": false }).to_string();
        };
        let fan_switch = ec
            .read_fan_switch_speed()
            .ok()
            .map(|(enabled, level)| json!({ "enabled": enabled, "level": level }));
        json!({
            "supported": true,
            "has_discrete_gpu_ec": ec.has_discrete_gpu_ec().ok(),
            "ac_auto_boot": ec.read_ac_auto_boot().ok(),
            "supports_type_c_power_priority": ec.supports_type_c_power_priority(),
            "type_c_power_priority": self.read_type_c_prio_str(ec),
            "fan_switch_speed": fan_switch,
            "lightbar_battery": ec.read_lightbar_battery_state().ok(),
            "touchpad_enabled": ec.read_touchpad_enabled().ok(),
            "storage_drain": ec.read_storage_drain().ok(),
            "tcc_target_temp_amd": ec.read_tcc_target_temp_amd().ok(),
            "win_key_lock": self.platform.read_win_lock().ok(),
            "diagnostics": ec.read_extended_ec_telemetry().ok(),
        })
        .to_string()
    }

    fn ec_ext_json<T: serde::Serialize>(
        &self,
        f: impl FnOnce(&dyn EcExtendedFeatures) -> Result<T, PlatformError>,
    ) -> String {
        let Some(_g) = self.enter_ec_ext_read() else {
            return "{}".to_string();
        };
        self.platform
            .ec_extended()
            .and_then(|ec| f(ec).ok())
            .and_then(|v| serde_json::to_string(&v).ok())
            .unwrap_or_else(|| "{}".to_string())
    }
    pub(super) fn ec_diagnostics_json_impl(&self) -> String {
        self.ec_ext_json(|ec| ec.read_extended_ec_telemetry())
    }
    pub(super) fn ec_has_discrete_gpu_impl(&self) -> bool {
        let Some(_g) = self.enter_ec_ext_read() else {
            return false;
        };
        self.platform
            .ec_extended()
            .and_then(|ec| ec.has_discrete_gpu_ec().ok())
            .unwrap_or(false)
    }
    pub(super) fn ec_get_win_key_lock_impl(&self) -> bool {
        let Some(_g) = self.enter_ec_ext_read() else {
            return false;
        };
        self.platform.read_win_lock().unwrap_or(false)
    }
    pub(super) fn ec_set_win_key_lock_impl(&self, locked: bool) -> bool {
        self.run_ec_ext_write(ArbiterPriority::P2Interactive, move |p| {
            p.set_win_lock(locked).is_ok()
        })
    }
    pub(super) fn ec_get_touchpad_locked_impl(&self) -> bool {
        let Some(_g) = self.enter_ec_ext_read() else {
            return false;
        };
        self.platform
            .ec_extended()
            .and_then(|ec| ec.read_touchpad_enabled().ok())
            == Some(false)
    }
    pub(super) fn ec_set_touchpad_locked_impl(&self, locked: bool) -> bool {
        self.run_ec_ext_op(ArbiterPriority::P2Interactive, move |ec| {
            ec.set_touchpad_enabled(!locked).is_ok()
        })
    }
    pub(super) fn ec_get_type_c_priority_impl(&self) -> String {
        let Some(_g) = self.enter_ec_ext_read() else {
            return "unsupported".to_string();
        };
        self.platform
            .ec_extended()
            .and_then(|ec| self.read_type_c_prio_str(ec))
            .unwrap_or("unsupported")
            .to_string()
    }
    pub(super) fn ec_set_type_c_priority_impl(&self, priority: &str) -> bool {
        let Some(prio) = parse_type_c_power_priority(priority) else {
            return false;
        };
        let prio_str = match prio {
            TypeCPowerPriority::Charging => "charging",
            TypeCPowerPriority::Performance => "performance",
        };
        let desired_prio = Arc::clone(&self.desired_type_c_priority);
        let ok = self.run_ec_ext_op(ArbiterPriority::P2Interactive, move |ec| {
            let ok = ec.set_type_c_power_priority(prio).is_ok();
            if ok {
                *desired_prio.lock().unwrap_or_else(|e| e.into_inner()) = Some(prio);
            }
            ok
        });
        if !ok {
            return false;
        }
        let persisted = self.update_settings_with_commit(
            |s| {
                s.extra
                    .insert(TYPE_C_POWER_PRIORITY_KEY.to_string(), json!(prio_str));
                Some(())
            },
            || {},
        );
        if persisted.is_none() {
            tracing::warn!(
                priority = prio_str,
                "Applied type_c_power_priority to EC but failed to persist to settings.json"
            );
            return false;
        }
        true
    }
    pub(super) fn ec_get_ac_auto_boot_impl(&self) -> bool {
        let Some(_g) = self.enter_ec_ext_read() else {
            return false;
        };
        self.platform
            .ec_extended()
            .and_then(|ec| ec.read_ac_auto_boot().ok())
            .unwrap_or(false)
    }
    pub(super) fn ec_set_ac_auto_boot_impl(&self, enabled: bool) -> bool {
        self.run_ec_ext_op(ArbiterPriority::P2Interactive, move |ec| {
            ec.set_ac_auto_boot(enabled).is_ok()
        })
    }
    pub(super) fn ec_get_lightbar_battery_json_impl(&self) -> String {
        self.ec_ext_json(|ec| ec.read_lightbar_battery_state())
    }
    pub(super) fn ec_set_lightbar_battery_json_impl(&self, json_str: &str) -> bool {
        let Ok(patch) = parse_lightbar_battery_patch(json_str) else {
            return false;
        };
        let rgb = match (patch.red, patch.green, patch.blue) {
            (Some(r), Some(g), Some(b)) => Some((r, g, b)),
            (None, None, None) => None,
            _ => return false,
        };
        let needs_reapply = Arc::new(AtomicBool::new(false));
        let needs_reapply_inner = Arc::clone(&needs_reapply);
        let ok = self.run_ec_ext_op(ArbiterPriority::P2Interactive, move |ec| {
            let prev = ec.read_lightbar_battery_state().ok().map(|s| s.enabled);
            if ec.set_lightbar_battery_power(patch.enabled).is_err() {
                return false;
            }
            if let Some((r, g, b)) = rgb {
                if ec.set_lightbar_battery_rgb(r, g, b).is_err() {
                    match prev {
                        Some(v) => {
                            if let Err(e) = ec.set_lightbar_battery_power(v) {
                                tracing::warn!(
                                    prev = v,
                                    err = %e,
                                    "Failed rolling back lightbar battery power; marking mode_reapply_pending and PartialDegraded"
                                );
                                needs_reapply_inner.store(true, Ordering::SeqCst);
                            }
                        }
                        None => {
                            tracing::warn!(
                                "Cannot roll back lightbar battery power: previous state unavailable; marking mode_reapply_pending and PartialDegraded"
                            );
                            needs_reapply_inner.store(true, Ordering::SeqCst);
                        }
                    }
                    return false;
                }
            }
            true
        });
        if !ok && needs_reapply.load(Ordering::SeqCst) {
            self.set_mode_reapply_pending(true);
            self.facade.state_store().commit_transition(|st| {
                st.applied.mode_reapply_pending = true;
                if *st.transition_status != TransitionStatus::Unknown {
                    *st.transition_status = TransitionStatus::PartialDegraded;
                }
            });
        }
        ok
    }
    pub(super) fn ec_get_storage_drain_json_impl(&self) -> String {
        self.ec_ext_json(|ec| ec.read_storage_drain())
    }
    pub(super) fn ec_set_storage_drain_json_impl(&self, json_str: &str) -> bool {
        let Ok(cmd) = parse_storage_drain_command(json_str) else {
            return false;
        };
        self.run_ec_ext_op(ArbiterPriority::P2Interactive, move |ec| match cmd {
            StorageDrainCommand::Start {
                minutes,
                target_percent,
            } => ec.start_storage_drain(minutes, target_percent).is_ok(),
            StorageDrainCommand::Stop => ec.stop_storage_drain().is_ok(),
        })
    }
    pub(super) fn ec_get_fan_switch_speed_json_impl(&self) -> String {
        let Some(_g) = self.enter_ec_ext_read() else {
            return "{}".to_string();
        };
        self.platform
            .ec_extended()
            .and_then(|ec| ec.read_fan_switch_speed().ok())
            .map(|(enabled, level)| json!({ "enabled": enabled, "level": level }).to_string())
            .unwrap_or_else(|| "{}".to_string())
    }
    pub(super) fn ec_set_fan_switch_speed_impl(&self, enabled: bool, level: u8) -> bool {
        ucc_dbus::ec_ext_dbus::is_valid_fan_switch_speed(level)
            && self.run_ec_ext_op(ArbiterPriority::P1ProfileTx, move |ec| {
                ec.set_fan_switch_speed(enabled, level).is_ok()
            })
    }
}
