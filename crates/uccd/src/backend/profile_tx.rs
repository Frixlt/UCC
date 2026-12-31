// SPDX-License-Identifier: GPL-3.0-or-later

//! Profile transaction engine, power reconciliation, and custom profile CRUD (`ISSUE-01`, `ISSUE-08`, `ISSUE-13`, `ISSUE-24`, `ISSUE-34`, `ISSUE-35`).

use super::profile_rollback::TxUndo;
use super::{
    unix_ms, ApplyOutcome, CommittedProfileRecord, DbusSignalEvent, InFlightTxGuard,
    LiveUccdBackend,
};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tracing::{debug, warn};
use ucc_config::{default_high_performance_profile, default_office_profile};
use ucc_core::{ProfileState, UccProfile};
use ucc_hardware::PlatformError;
use ucc_lighting::LightbarPowerMode;

use super::MAX_CUSTOM_PROFILES;
const MAX_PROFILE_JSON_BYTES: usize = 1024 * 1024;
const RECONCILE_FAIL_BASE_BACKOFF_MS: u64 = 1_000;
const RECONCILE_FAIL_MAX_BACKOFF_MS: u64 = 30_000;

pub(super) struct ReconcileFailureBackoff {
    consecutive_failures: u32,
    next_retry_at: Instant,
    state_key: String,
    effective_mode: ProfileState,
    commit_epoch: u64,
    failed_profile: UccProfile,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TempProfileOp {
    Keep,
    Clear,
    Set { id: String, from_lease: bool },
}

fn policy_json_matches_meta(
    prev_json: &str,
    real_power_source: &str,
    revision: u64,
    wc_connected: bool,
) -> bool {
    let wc_suffix = if wc_connected {
        ",\"water_cooler_connected\":true}"
    } else {
        ",\"water_cooler_connected\":false}"
    };
    let Some(before_wc) = prev_json.strip_suffix(wc_suffix) else {
        return false;
    };
    let Some((prefix, rev_str)) = before_wc.rsplit_once(",\"revision\":") else {
        return false;
    };
    if rev_str.parse::<u64>().ok() != Some(revision) {
        return false;
    }
    let Some(before_apps) = prefix.split(",\"registered_apps\":").next() else {
        return false;
    };
    before_apps
        .rsplit_once(",\"real_power_source\":\"")
        .and_then(|(_, rest)| rest.strip_suffix('"'))
        == Some(real_power_source)
}

impl LiveUccdBackend {
    pub(super) fn apply_fan_and_device_state_locked(
        &self,
        profile: &UccProfile,
        apply_display_webcam: bool,
    ) -> bool {
        self.apply_fan_and_device_state_locked_checked(profile, apply_display_webcam, false)
    }

    pub(super) fn apply_fan_and_device_state_locked_checked(
        &self,
        profile: &UccProfile,
        apply_display_webcam: bool,
        allow_during_shutdown_rollback: bool,
    ) -> bool {
        let shutdown_aborted = || {
            self.rollback_aborted()
                || (!allow_during_shutdown_rollback
                    && (self.write_aborted_by_shutdown()
                        || !self.allows_runtime_resume_reconcile()))
        };
        if shutdown_aborted() {
            return false;
        }
        let mut device_ok = true;
        if apply_display_webcam {
            if profile.display.use_brightness
                && self.discover_backlight_device().is_some()
                && !self.set_display_brightness_internal_checked(
                    profile.display.brightness,
                    allow_during_shutdown_rollback,
                )
            {
                device_ok = false;
            }
            if shutdown_aborted() {
                return false;
            }
            if profile.webcam.use_status
                && self.webcam_sw_available_impl()
                && !self.set_webcam_internal_checked(
                    profile.webcam.status,
                    allow_during_shutdown_rollback,
                )
            {
                device_ok = false;
            }
        }

        if shutdown_aborted() {
            return false;
        }

        let fan_enabled = self
            .read_rw(&self.settings)
            .fan_control_enabled
            .unwrap_or(profile.fan.use_control)
            && profile.fan.use_control;
        {
            let mut temp_curves = self.lock_mutex(&self.temporary_fan_curves);
            let mut temp_saved = self.lock_mutex(&self.temporary_saved_fan_profile_id);
            let mut fc = self.lock_mutex(&self.fan_controller);
            if shutdown_aborted() {
                return false;
            }
            self.fan_control_enabled
                .store(fan_enabled, Ordering::SeqCst);
            *temp_curves = None;
            *temp_saved = None;
            fc.clear_temporary_curves();
            self.facade.clear_applied_temp_fan_lease();
            fc.set_same_speed(profile.fan.same_speed);
            fc.set_profile(self.fan_profile_from_ucc_profile(profile));
            if !fan_enabled {
                if shutdown_aborted() {
                    device_ok = false;
                    self.set_mode_reapply_pending(true);
                } else if let Err(e) = fc.restore_auto(self.platform.as_ref()) {
                    if !matches!(e, ucc_hardware::PlatformError::Unsupported(_)) {
                        warn!("Failed restoring auto fan control for non-controlled profile: {e}");
                        device_ok = false;
                        self.set_mode_reapply_pending(true);
                    }
                }
            }
        }

        if shutdown_aborted() {
            return false;
        }

        // Preserve explicit user disablement and runtime enablement across profile reconciles.
        if profile.fan.enable_water_cooler
            && self.water_cooler_available.load(Ordering::SeqCst)
            && !self.water_cooler_user_disabled.load(Ordering::SeqCst)
        {
            self.water_cooler_enabled.store(true, Ordering::SeqCst);
        }
        {
            let mut cooler = self.lock_mutex(&self.cooler_controller);
            if shutdown_aborted() {
                return false;
            }
            if !self.is_ble_cooler_poisoned() {
                cooler.apply_manual_profile_targets(
                    profile.fan.manual_fan_speed,
                    profile.fan.manual_pump_voltage,
                );
                cooler.set_mode(if profile.fan.auto_control_wc {
                    ucc_hardware::CoolerMode::Auto
                } else {
                    ucc_hardware::CoolerMode::Manual
                });
                if shutdown_aborted() {
                    device_ok = false;
                    self.set_mode_reapply_pending(true);
                } else {
                    self.apply_active_cooler_targets_locked(&mut cooler, profile);
                }
            }
        }
        device_ok
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply_profile_internal(
        &self,
        profile: &UccProfile,
        emit_signal: bool,
        persist_state_updates: Option<&[(String, String)]>,
        target_state_key: Option<&str>,
        persist_profile_update: Option<(&UccProfile, bool)>,
        expected_stored_profile: Option<&UccProfile>,
        temp_profile_op: TempProfileOp,
    ) -> ApplyOutcome {
        self.apply_profile_txn(
            profile,
            emit_signal,
            persist_state_updates,
            target_state_key,
            persist_profile_update,
            expected_stored_profile,
            None,
            temp_profile_op,
        )
    }

    fn reconcile_latest_recording(&self, undo: TxUndo, rollback_failed: &mut bool) -> ApplyOutcome {
        let outcome = self.reconcile_to_latest_committed(undo);
        if matches!(outcome, ApplyOutcome::Failed) {
            *rollback_failed = true;
        }
        outcome
    }

    fn reconcile_latest_locked_recording(
        &self,
        undo: &mut TxUndo,
        guard: &std::sync::MutexGuard<'_, ()>,
        rollback_failed: &mut bool,
    ) -> ApplyOutcome {
        let outcome = self.reconcile_to_latest_committed_locked(undo, guard);
        if matches!(outcome, ApplyOutcome::Failed) {
            *rollback_failed = true;
        }
        outcome
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_profile_txn(
        &self,
        profile: &UccProfile,
        emit_signal: bool,
        persist_state_updates: Option<&[(String, String)]>,
        target_state_key: Option<&str>,
        persist_profile_update: Option<(&UccProfile, bool)>,
        expected_stored_profile: Option<&UccProfile>,
        delete_profile_id: Option<&str>,
        temp_profile_op: TempProfileOp,
    ) -> ApplyOutcome {
        self.apply_profile_txn_with_resume(
            profile,
            emit_signal,
            persist_state_updates,
            target_state_key,
            persist_profile_update,
            expected_stored_profile,
            delete_profile_id,
            temp_profile_op,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply_profile_txn_with_resume(
        &self,
        profile: &UccProfile,
        emit_signal: bool,
        persist_state_updates: Option<&[(String, String)]>,
        target_state_key: Option<&str>,
        persist_profile_update: Option<(&UccProfile, bool)>,
        expected_stored_profile: Option<&UccProfile>,
        delete_profile_id: Option<&str>,
        temp_profile_op: TempProfileOp,
        allow_during_resume: bool,
    ) -> ApplyOutcome {
        self.apply_profile_txn_with_deleted_name(
            profile,
            emit_signal,
            persist_state_updates,
            target_state_key,
            persist_profile_update,
            expected_stored_profile,
            delete_profile_id,
            temp_profile_op,
            allow_during_resume,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_profile_txn_with_deleted_name(
        &self,
        profile: &UccProfile,
        emit_signal: bool,
        persist_state_updates: Option<&[(String, String)]>,
        target_state_key: Option<&str>,
        persist_profile_update: Option<(&UccProfile, bool)>,
        expected_stored_profile: Option<&UccProfile>,
        delete_profile_id: Option<&str>,
        temp_profile_op: TempProfileOp,
        allow_during_resume: bool,
        deleted_profile_name_out: Option<&mut Option<String>>,
    ) -> ApplyOutcome {
        let lifecycle_ok = if allow_during_resume {
            self.allows_runtime_resume_reconcile()
        } else {
            self.allows_runtime_mutation()
        };
        if self.shutting_down.load(Ordering::SeqCst)
            || self.shutdown_wait_expired.load(Ordering::SeqCst)
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_ec_poisoned()
            || ucc_config::is_read_only_preview()
            || !lifecycle_ok
        {
            return ApplyOutcome::Failed;
        }
        // #57 (C05 / M16.TRANS): Fail closed on all live profile mutations when startup journal
        // replay detected corruption, incompatible schema, or unresolved transactions.
        if self.is_tx_journal_blocked() {
            warn!(
                profile_id = %profile.id,
                "Profile apply blocked: durable TxJournal recovery required or durability_unknown"
            );
            return ApplyOutcome::Failed;
        }
        if let Err(err) = profile.validate() {
            warn!(
                profile_id = %profile.id,
                error = ?err,
                "Profile apply failed: validation error"
            );
            return ApplyOutcome::Failed;
        }
        let committed_profile = self.resolve_profile_with_fan_preset(profile);

        // #57 / W-R2 P0-2 / R4-P1 #1: `apply_profile_txn_inner` opens a settings-only durable
        // `NotStarted` intent on the software-only active-lease fast-path and a full 3-resource
        // durable `NotStarted` intent before hardware dispatch (fail-closed on unwritable/ENOSPC
        // storage), committing the terminal record on exit without mutating `StateStore`
        // prematurely.
        let _outer_durability_flush = DeferredJournalDurabilityFlush(&self.facade);
        let mut journal_tx_guard: Option<DurableProfileJournalGuard<'_>> = None;
        let mut rollback_failed = false;
        let mut hw_dispatched = false;
        let outcome = self.apply_profile_txn_inner(
            &committed_profile,
            emit_signal,
            persist_state_updates,
            target_state_key,
            persist_profile_update,
            expected_stored_profile,
            delete_profile_id,
            &temp_profile_op,
            allow_during_resume,
            &mut journal_tx_guard,
            &mut rollback_failed,
            &mut hw_dispatched,
            deleted_profile_name_out,
        );
        self.flush_pending_facade_partial_degraded();
        if let Some(ref mut guard) = journal_tx_guard {
            let final_state = match outcome {
                ApplyOutcome::Committed => ucc_contracts::WriteState::ConfirmedApplied,
                ApplyOutcome::OutcomeUnknown => ucc_contracts::WriteState::OutcomeUnknown,
                ApplyOutcome::StaleRevision | ApplyOutcome::SupersededReconciled => {
                    if rollback_failed {
                        ucc_contracts::WriteState::CompensationFailed
                    } else {
                        ucc_contracts::WriteState::Compensated
                    }
                }
                ApplyOutcome::Failed => {
                    if rollback_failed {
                        ucc_contracts::WriteState::CompensationFailed
                    } else if self.shutdown_wait_expired.load(Ordering::SeqCst) {
                        ucc_contracts::WriteState::OutcomeUnknown
                    } else if !hw_dispatched {
                        ucc_contracts::WriteState::ConfirmedNotApplied
                    } else {
                        ucc_contracts::WriteState::Compensated
                    }
                }
            };
            if !guard.finish(final_state) {
                // C05: Hardware operation ran, but terminal outcome persistence failed.
                // Never publish commit confirmation or ProfileChanged; surface OutcomeUnknown
                // and preserve the durability_unknown fence until recovery.
                return ApplyOutcome::OutcomeUnknown;
            }
        }
        outcome
    }

    /// Single source of truth for whether a profile transaction updates the committed base
    /// profile in `StateStore` (`R4-W5-3`).
    fn txn_updates_base_profile(
        &self,
        temp_profile_op: &TempProfileOp,
        persist_state_updates: Option<&[(String, String)]>,
        delete_profile_id: Option<&str>,
        target_state_key: Option<&str>,
    ) -> bool {
        let is_ad_hoc_apply_profile = persist_state_updates.is_none()
            && delete_profile_id.is_none()
            && target_state_key.is_some();
        (matches!(temp_profile_op, TempProfileOp::Clear) && !is_ad_hoc_apply_profile)
            || (matches!(temp_profile_op, TempProfileOp::Keep)
                && self.read_rw(&self.temp_profile_name).is_none())
    }

    /// Publishes the committed profile to `StateStore` and emits `ProfileApplied` / `ProfileChanged`.
    /// Must only be called AFTER dropping `hw_reconcile_lock` and `config_manager` (`W11-02`).
    #[allow(clippy::too_many_arguments)]
    fn publish_committed_profile_unlocked(
        &self,
        committed_profile: &UccProfile,
        temp_profile_op: &TempProfileOp,
        persist_state_updates: Option<&[(String, String)]>,
        delete_profile_id: Option<&str>,
        target_state_key: Option<&str>,
        emit_signal: bool,
        commit_epoch: u64,
        tx_committed_active_rev: Option<u64>,
        committed_base_sync_seq: Option<u64>,
    ) {
        if self.profile_commit_epoch.load(Ordering::SeqCst) != commit_epoch {
            return;
        }
        let mut cur = self
            .pending_facade_partial_degraded_epoch
            .load(Ordering::SeqCst);
        while cur != u64::MAX && cur < commit_epoch {
            match self.pending_facade_partial_degraded_epoch.compare_exchange(
                cur,
                u64::MAX,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(next) => cur = next,
            }
        }
        let reapply_pending = self.mode_reapply_pending.load(Ordering::SeqCst)
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_ec_poisoned()
            || self.is_tx_journal_blocked();
        if self.txn_updates_base_profile(
            temp_profile_op,
            persist_state_updates,
            delete_profile_id,
            target_state_key,
        ) {
            let revoke_profile_bound_leases = matches!(temp_profile_op, TempProfileOp::Clear)
                && (persist_state_updates.is_some() || delete_profile_id.is_some());
            let base_seq_guard = committed_base_sync_seq
                .map(|expected_seq| (&self.base_profile_sync_seq, expected_seq));
            let (synced, emitted) = self
                .facade
                .sync_committed_base_profile_at_epoch_with_guards(
                    &committed_profile.id,
                    revoke_profile_bound_leases,
                    true,
                    reapply_pending,
                    Some(&self.mode_reapply_pending),
                    Some((&self.profile_commit_epoch, commit_epoch)),
                    base_seq_guard,
                );
            // R4-W5-1 / R4-W6-1: When `execute_profile_tx` already wrote `committed_profile.id`
            // into `StateStore::desired.active_profile_id`, `sync_committed_base_profile_at_epoch`
            // returns `emitted == false`. Publish `SystemEvent::ProfileApplied` once here without
            // an external `pre_sync_active` TOCTOU read.
            if synced
                && !emitted
                && self.profile_commit_epoch.load(Ordering::SeqCst) == commit_epoch
            {
                if let Some(tx_rev) = tx_committed_active_rev {
                    let post_sync_snap = self.facade.state_store().load();
                    if post_sync_snap.desired.active_profile_id == committed_profile.id
                        && self.facade.active_temp_profile_lease_target().is_none()
                    {
                        self.facade.event_bus().emit_state(
                            ucc_contracts::SystemEvent::ProfileApplied {
                                profile_id: committed_profile.id.clone(),
                                keyboard_profile_id: String::new(),
                                fan_profile_id: String::new(),
                                generation: post_sync_snap.published_revision.max(tx_rev),
                            },
                        );
                    }
                }
            }
        } else {
            let _ = self.facade.revoke_profile_bound_temp_fan_curves_leases();
            let allow_clear_degraded = !matches!(
                temp_profile_op,
                TempProfileOp::Set {
                    from_lease: true,
                    ..
                }
            );
            let mut active_changed_in_publish = false;
            let _ = self
                .facade
                .state_store()
                .try_commit_transition_result(None, |st| {
                    if self.profile_commit_epoch.load(Ordering::SeqCst) != commit_epoch {
                        return Err(());
                    }
                    let mut changed = false;
                    let active_lease_target = self.facade.active_temp_profile_lease_target();
                    let lease_mismatches_committed =
                        active_lease_target.as_deref().is_some_and(|t| {
                            self.resolve_temp_profile_alias(t) != committed_profile.id
                        });
                    if allow_clear_degraded && active_lease_target.is_none() {
                        if st.desired.active_profile_id != committed_profile.id {
                            active_changed_in_publish = true;
                            st.desired.active_profile_id = committed_profile.id.clone();
                            changed = true;
                        }
                        if st.applied.committed_profile_id.as_deref()
                            != Some(committed_profile.id.as_str())
                        {
                            st.applied.committed_profile_id = Some(committed_profile.id.clone());
                            changed = true;
                        }
                    }
                    let effective_pending = (allow_clear_degraded && lease_mismatches_committed)
                        || reapply_pending
                        || self.mode_reapply_pending.load(Ordering::SeqCst)
                        || st.applied.durability_unknown
                        || self.is_tx_journal_blocked();
                    if effective_pending {
                        if !st.applied.mode_reapply_pending {
                            st.applied.mode_reapply_pending = true;
                            changed = true;
                        }
                    } else if allow_clear_degraded && st.applied.mode_reapply_pending {
                        st.applied.mode_reapply_pending = false;
                        changed = true;
                    }
                    if effective_pending {
                        if !matches!(
                            *st.transition_status,
                            ucc_daemon_core::TransitionStatus::Unknown
                                | ucc_daemon_core::TransitionStatus::PartialDegraded
                        ) {
                            *st.transition_status =
                                ucc_daemon_core::TransitionStatus::PartialDegraded;
                            changed = true;
                        }
                    } else if allow_clear_degraded
                        && !lease_mismatches_committed
                        && *st.transition_status
                            == ucc_daemon_core::TransitionStatus::PartialDegraded
                        && self.facade.can_converge_status_preconditions(
                            st.observed.lifecycle,
                            st.observed.thermal_safety,
                            st.applied.durability_unknown,
                            &st.observed.domain_health,
                        )
                    {
                        *st.transition_status = ucc_daemon_core::TransitionStatus::Converged;
                        changed = true;
                    }
                    if changed {
                        Ok(())
                    } else {
                        Err(())
                    }
                });
            if allow_clear_degraded
                && self.profile_commit_epoch.load(Ordering::SeqCst) == commit_epoch
                && self.facade.active_temp_profile_lease_target().is_none()
                && (active_changed_in_publish || tx_committed_active_rev.is_some())
            {
                let post_sync_snap = self.facade.state_store().load();
                if post_sync_snap.desired.active_profile_id == committed_profile.id {
                    self.facade.event_bus().emit_state(
                        ucc_contracts::SystemEvent::ProfileApplied {
                            profile_id: committed_profile.id.clone(),
                            keyboard_profile_id: String::new(),
                            fan_profile_id: String::new(),
                            generation: post_sync_snap
                                .published_revision
                                .max(tx_committed_active_rev.unwrap_or(0)),
                        },
                    );
                }
            }
        }
        if emit_signal
            && self.profile_commit_epoch.load(Ordering::SeqCst) == commit_epoch
            && !self.is_tx_journal_blocked()
        {
            self.emit_profile_changed(committed_profile);
        }
    }

    pub(super) fn txn_aborted_for_live_hw(&self, lifecycle_ok: bool) -> bool {
        self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_ec_poisoned()
            || !lifecycle_ok
    }

    fn abort_apply_on_live_hw_abort(
        &self,
        undo: TxUndo,
        start_epoch: u64,
        rollback_failed: &mut bool,
    ) -> ApplyOutcome {
        if self.write_aborted_by_shutdown() {
            return self.abort_apply_on_shutdown(undo, start_epoch, rollback_failed);
        }
        *rollback_failed = true;
        self.mark_rollback_dirty_if_live_abort();
        ApplyOutcome::Failed
    }

    fn check_phase3_abort_locked(
        &self,
        allow_during_resume: bool,
        undo: &mut TxUndo,
        start_epoch: u64,
        rollback_failed: &mut bool,
        guard: &std::sync::MutexGuard<'_, ()>,
    ) -> Option<ApplyOutcome> {
        if self.write_aborted_by_shutdown() {
            return Some(self.abort_apply_on_shutdown_locked(
                undo,
                start_epoch,
                rollback_failed,
                guard,
            ));
        }
        let lifecycle_ok = if allow_during_resume {
            self.allows_runtime_resume_reconcile()
        } else {
            self.allows_runtime_mutation()
        };
        if self.cooler_suspending.load(Ordering::SeqCst) || self.is_ec_poisoned() || !lifecycle_ok {
            *rollback_failed = true;
            self.mark_rollback_dirty_if_live_abort_locked();
            return Some(ApplyOutcome::Failed);
        }
        None
    }

    fn rollback_phase3_error_locked(
        &self,
        allow_during_resume: bool,
        undo: &mut TxUndo,
        start_epoch: u64,
        rollback_failed: &mut bool,
        guard: &std::sync::MutexGuard<'_, ()>,
    ) -> ApplyOutcome {
        if let Some(aborted) = self.check_phase3_abort_locked(
            allow_during_resume,
            undo,
            start_epoch,
            rollback_failed,
            guard,
        ) {
            return aborted;
        }
        if !self.rollback_tx_locked(undo, Some(start_epoch), guard) {
            *rollback_failed = true;
        }
        ApplyOutcome::Failed
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_profile_txn_inner<'a>(
        &'a self,
        committed_profile: &UccProfile,
        emit_signal: bool,
        persist_state_updates: Option<&[(String, String)]>,
        target_state_key: Option<&str>,
        persist_profile_update: Option<(&UccProfile, bool)>,
        expected_stored_profile: Option<&UccProfile>,
        delete_profile_id: Option<&str>,
        temp_profile_op: &TempProfileOp,
        allow_during_resume: bool,
        journal_tx_guard: &mut Option<DurableProfileJournalGuard<'a>>,
        rollback_failed: &mut bool,
        hw_dispatched: &mut bool,
        mut deleted_profile_name_out: Option<&mut Option<String>>,
    ) -> ApplyOutcome {
        let _durability_flush = DeferredJournalDurabilityFlush(&self.facade);
        let profile = committed_profile;
        let is_lease_apply = matches!(
            temp_profile_op,
            TempProfileOp::Set {
                from_lease: true,
                ..
            }
        );

        // R10-A2-01: When an active TempProfile lease (including LeasePriority::Safety) is held,
        // legacy profile/state-map paths must never overwrite the leased hardware state.
        // State-map / profile-catalog updates persist in software and update desired base_profile_id
        // without touching hardware; direct non-persisting legacy applies are rejected.
        if !is_lease_apply {
            if let Some(del_id) = delete_profile_id {
                let del_name = self
                    .read_rw(&self.settings)
                    .profiles
                    .get(del_id)
                    .map(|p| p.name.clone());
                if self
                    .facade
                    .has_active_safety_temp_profile_lease_for(del_id, del_name.as_deref())
                {
                    return ApplyOutcome::Failed;
                }
            }
            if let Some((lease_target, lease_priority)) =
                self.facade.active_temp_profile_lease_target_with_priority()
            {
                let is_safety_lease = lease_priority == ucc_contracts::LeasePriority::Safety;
                let resolved_lease_id = self.resolve_temp_profile_alias(&lease_target);
                let updating_same_leased_profile = !is_safety_lease
                    && persist_profile_update.is_some()
                    && committed_profile.id == resolved_lease_id;
                let deleting_leased_profile =
                    !is_safety_lease && delete_profile_id == Some(resolved_lease_id.as_str());
                if !updating_same_leased_profile && !deleting_leased_profile {
                    if persist_state_updates.is_some()
                        || persist_profile_update.is_some()
                        || delete_profile_id.is_some()
                    {
                        let _guard = self.lock_mutex(&self.hw_reconcile_lock);
                        if let Some(del_id) = delete_profile_id {
                            let del_name = self
                                .read_rw(&self.settings)
                                .profiles
                                .get(del_id)
                                .map(|p| p.name.clone());
                            if self.facade.has_active_safety_temp_profile_lease_for(
                                del_id,
                                del_name.as_deref(),
                            ) {
                                return ApplyOutcome::Failed;
                            }
                        }
                        // R5-R3-03: Re-verify active TempProfile lease under hw_reconcile_lock
                        // before committing the software-only fast-path.
                        let lease_still_defers = self
                            .facade
                            .active_temp_profile_lease_target_with_priority()
                            .is_some_and(|(live_lease_target, live_priority)| {
                                let live_is_safety =
                                    live_priority == ucc_contracts::LeasePriority::Safety;
                                let live_resolved_id =
                                    self.resolve_temp_profile_alias(&live_lease_target);
                                let live_updating_same = !live_is_safety
                                    && persist_profile_update.is_some()
                                    && committed_profile.id == live_resolved_id;
                                let live_deleting_leased = !live_is_safety
                                    && delete_profile_id == Some(live_resolved_id.as_str());
                                !live_updating_same && !live_deleting_leased
                            });
                        if lease_still_defers {
                            let lifecycle_ok = if allow_during_resume {
                                self.allows_runtime_resume_reconcile()
                            } else {
                                self.allows_runtime_mutation()
                            };
                            if self.write_aborted_by_shutdown() || !lifecycle_ok {
                                return ApplyOutcome::Failed;
                            }
                            if self.is_tx_journal_blocked() {
                                return ApplyOutcome::OutcomeUnknown;
                            }
                            if !self.is_vendor_unsupported() {
                                match self.begin_durable_profile_journal_intent_inner(
                                    &committed_profile.id,
                                    true,
                                ) {
                                    Some(mut jg) => {
                                        if !jg.record_in_flight() {
                                            // Drop `jg` without assigning to `*journal_tx_guard` so
                                            // `guard.finish(WriteState::OutcomeUnknown)` does not call
                                            // `mark_dispatched()` a second time; `record_in_flight()`
                                            // already latched `durability_unknown` and dropping `jg`
                                            // leaves the intent unresolved on disk.
                                            return ApplyOutcome::OutcomeUnknown;
                                        }
                                        *journal_tx_guard = Some(jg);
                                    }
                                    None => {
                                        warn!(
                                            profile_id = %committed_profile.id,
                                            "Profile settings-only apply blocked: durable TxJournal intent write failed"
                                        );
                                        return ApplyOutcome::Failed;
                                    }
                                }
                            }
                            let mut stale_err = false;
                            let mut deleted_name: Option<String> = None;
                            let mut updates_base = false;
                            let (updated, durability_unknown) = self
                                .update_settings_with_commit_deferred(
                                    |s| {
                                        if let Some(expected) = expected_stored_profile {
                                            match s.get_profile_or_builtin(&expected.id) {
                                                None => return None,
                                                Some(current) if current != expected => {
                                                    stale_err = true;
                                                    return None;
                                                }
                                                Some(_) => {}
                                            }
                                        }
                                        if let Some((updated_prof, require_existing)) =
                                            persist_profile_update
                                        {
                                            if super::profile_readback::is_builtin_profile_id(
                                                &updated_prof.id,
                                            ) || (require_existing
                                                && !s.profiles.contains_key(&updated_prof.id))
                                            {
                                                return None;
                                            }
                                            if !s.profiles.contains_key(&updated_prof.id) {
                                                let custom_count = s
                                                .profiles
                                                .keys()
                                                .filter(|id| {
                                                    !super::profile_readback::is_builtin_profile_id(
                                                        id,
                                                    )
                                                })
                                                .count();
                                                if custom_count >= MAX_CUSTOM_PROFILES {
                                                    return None;
                                                }
                                            }
                                            s.profiles.insert(
                                                updated_prof.id.clone(),
                                                updated_prof.clone(),
                                            );
                                        }
                                        if let Some(del_id) = delete_profile_id {
                                            if super::profile_readback::is_builtin_profile_id(
                                                del_id,
                                            ) || del_id == committed_profile.id
                                            {
                                                return None;
                                            }
                                            let removed = s.profiles.remove(del_id)?;
                                            deleted_name = Some(removed.name);
                                            let fallback_id = default_office_profile().id;
                                            for target in s.state_map.values_mut() {
                                                if target == del_id {
                                                    *target = fallback_id.clone();
                                                }
                                            }
                                        }
                                        if let Some(updates) = persist_state_updates {
                                            if updates.iter().any(|(_, pid)| {
                                                !pid.is_empty()
                                                    && s.get_profile_or_builtin(pid).is_none()
                                            }) {
                                                return None;
                                            }
                                            for (k, pid) in updates {
                                                if pid.is_empty() {
                                                    s.state_map.remove(k);
                                                } else {
                                                    s.state_map.insert(k.clone(), pid.clone());
                                                }
                                            }
                                        }
                                        Some(())
                                    },
                                    || {
                                        updates_base = self.txn_updates_base_profile(
                                            temp_profile_op,
                                            persist_state_updates,
                                            delete_profile_id,
                                            target_state_key,
                                        );
                                    },
                                );
                            if updated.is_none() {
                                if let Some(jg) = journal_tx_guard.as_mut() {
                                    if !jg.finish(ucc_contracts::WriteState::ConfirmedNotApplied) {
                                        return ApplyOutcome::OutcomeUnknown;
                                    }
                                }
                                return if stale_err {
                                    ApplyOutcome::StaleRevision
                                } else {
                                    ApplyOutcome::Failed
                                };
                            }
                            if durability_unknown || self.is_tx_journal_blocked() {
                                drop(_guard);
                                if durability_unknown {
                                    self.facade.mark_journal_durability_unknown();
                                }
                                return ApplyOutcome::OutcomeUnknown;
                            }
                            if let Some(slot) = deleted_profile_name_out.as_deref_mut() {
                                *slot = deleted_name;
                            }
                            let pending_base_sync = if updates_base {
                                *self.lock_mutex(&self.last_applied_profile_state) = None;
                                let sync_seq = self
                                    .base_profile_sync_seq
                                    .fetch_add(1, Ordering::SeqCst)
                                    .wrapping_add(1);
                                Some((
                                    self.base_profile_id_for_current_power_state(),
                                    self.profile_commit_epoch.load(Ordering::SeqCst),
                                    sync_seq,
                                ))
                            } else {
                                None
                            };
                            drop(_guard);
                            if let Some((next_base, commit_epoch, sync_seq)) = pending_base_sync {
                                if !self.is_tx_journal_blocked() {
                                    let _ = self.facade.state_store().try_commit_transition_result(
                                        None,
                                        |st| {
                                            if self.profile_commit_epoch.load(Ordering::SeqCst)
                                                != commit_epoch
                                                || self.base_profile_sync_seq.load(Ordering::SeqCst)
                                                    != sync_seq
                                            {
                                                return Err(());
                                            }
                                            let mut changed = false;
                                            if st.desired.base_profile_id != next_base {
                                                st.desired.base_profile_id = next_base.clone();
                                                changed = true;
                                            }
                                            if let Some(live_lease) =
                                                self.facade.active_temp_profile_lease_target()
                                            {
                                                if st.desired.active_profile_id != live_lease {
                                                    st.desired.active_profile_id = live_lease;
                                                    changed = true;
                                                }
                                            }
                                            if changed {
                                                Ok(())
                                            } else {
                                                Err(())
                                            }
                                        },
                                    );
                                }
                            }
                            return ApplyOutcome::Committed;
                        }
                        drop(_guard);
                    } else {
                        warn!(
                            profile_id = %committed_profile.id,
                            active_lease = %lease_target,
                            "Blocked legacy profile hardware apply while TempProfile lease is active"
                        );
                        return ApplyOutcome::Failed;
                    }
                }
            }
        }

        if self.is_vendor_unsupported() {
            {
                let _guard = self.lock_mutex(&self.hw_reconcile_lock);
                let lifecycle_ok = if allow_during_resume {
                    self.allows_runtime_resume_reconcile()
                } else {
                    self.allows_runtime_mutation()
                };
                if self.write_aborted_by_shutdown() || !lifecycle_ok {
                    return ApplyOutcome::Failed;
                }
                if self.is_tx_journal_blocked() {
                    return ApplyOutcome::OutcomeUnknown;
                }
                if !matches!(
                    temp_profile_op,
                    TempProfileOp::Set {
                        from_lease: true,
                        ..
                    }
                ) {
                    if let Some(del_id) = delete_profile_id {
                        let del_name = self
                            .read_rw(&self.settings)
                            .profiles
                            .get(del_id)
                            .map(|p| p.name.clone());
                        if self
                            .facade
                            .has_active_safety_temp_profile_lease_for(del_id, del_name.as_deref())
                        {
                            return ApplyOutcome::Failed;
                        }
                    }
                    if let Some((lease_target, lease_priority)) =
                        self.facade.active_temp_profile_lease_target_with_priority()
                    {
                        let is_safety_lease =
                            lease_priority == ucc_contracts::LeasePriority::Safety;
                        let resolved_lease_id = self.resolve_temp_profile_alias(&lease_target);
                        let updating_same_leased_profile = !is_safety_lease
                            && persist_profile_update.is_some()
                            && committed_profile.id == resolved_lease_id;
                        let deleting_leased_profile = !is_safety_lease
                            && delete_profile_id == Some(resolved_lease_id.as_str());
                        if !updating_same_leased_profile && !deleting_leased_profile {
                            return ApplyOutcome::StaleRevision;
                        }
                    }
                }
                if persist_state_updates.is_some()
                    || persist_profile_update.is_some()
                    || delete_profile_id.is_some()
                {
                    let mut stale_err = false;
                    let mut deleted_name: Option<String> = None;
                    let (updated, durability_unknown) = self.update_settings_with_commit_deferred(
                        |s| {
                            if let Some(expected) = expected_stored_profile {
                                match s.get_profile_or_builtin(&expected.id) {
                                    None => return None,
                                    Some(current) if current != expected => {
                                        stale_err = true;
                                        return None;
                                    }
                                    Some(_) => {}
                                }
                            }
                            if let Some((updated_prof, require_existing)) = persist_profile_update {
                                if super::profile_readback::is_builtin_profile_id(&updated_prof.id)
                                    || (require_existing
                                        && !s.profiles.contains_key(&updated_prof.id))
                                {
                                    return None;
                                }
                                if !s.profiles.contains_key(&updated_prof.id) {
                                    let custom_count = s
                                        .profiles
                                        .keys()
                                        .filter(|id| {
                                            !super::profile_readback::is_builtin_profile_id(id)
                                        })
                                        .count();
                                    if custom_count >= MAX_CUSTOM_PROFILES {
                                        return None;
                                    }
                                }
                                s.profiles
                                    .insert(updated_prof.id.clone(), updated_prof.clone());
                            }
                            if let Some(del_id) = delete_profile_id {
                                if super::profile_readback::is_builtin_profile_id(del_id)
                                    || del_id == committed_profile.id
                                {
                                    return None;
                                }
                                let removed = s.profiles.remove(del_id)?;
                                deleted_name = Some(removed.name);
                                let fallback_id = default_office_profile().id;
                                for target in s.state_map.values_mut() {
                                    if target == del_id {
                                        *target = fallback_id.clone();
                                    }
                                }
                            }
                            if let Some(updates) = persist_state_updates {
                                if updates.iter().any(|(_, pid)| {
                                    !pid.is_empty() && s.get_profile_or_builtin(pid).is_none()
                                }) {
                                    return None;
                                }
                                for (k, pid) in updates {
                                    if pid.is_empty() {
                                        s.state_map.remove(k);
                                    } else {
                                        s.state_map.insert(k.clone(), pid.clone());
                                    }
                                }
                            }
                            Some(())
                        },
                        || {},
                    );
                    if updated.is_none() {
                        drop(_guard);
                        if durability_unknown {
                            self.facade.mark_journal_durability_unknown();
                        }
                        return if stale_err {
                            ApplyOutcome::StaleRevision
                        } else {
                            ApplyOutcome::Failed
                        };
                    }
                    if durability_unknown || self.is_tx_journal_blocked() {
                        drop(_guard);
                        if durability_unknown {
                            self.facade.mark_journal_durability_unknown();
                        }
                        return ApplyOutcome::OutcomeUnknown;
                    }
                    if let Some(slot) = deleted_profile_name_out.as_deref_mut() {
                        *slot = deleted_name;
                    }
                } else if let Some(expected) = expected_stored_profile {
                    let _cfg_guard = self.lock_mutex(&self.config_manager);
                    let s = self.read_rw(&self.settings);
                    match s.get_profile_or_builtin(&expected.id) {
                        None => return ApplyOutcome::Failed,
                        Some(current) if current != expected => {
                            return ApplyOutcome::StaleRevision;
                        }
                        Some(_) => {}
                    }
                }
                *self.lock_mutex(&self.temporary_fan_curves) = None;
                *self.lock_mutex(&self.temporary_saved_fan_profile_id) = None;
                self.lock_mutex(&self.fan_controller)
                    .clear_temporary_curves();
                self.facade.clear_applied_temp_fan_lease();
                match temp_profile_op {
                    TempProfileOp::Keep => {}
                    TempProfileOp::Clear => {
                        *self.write_rw(&self.temp_profile_name) = None;
                    }
                    TempProfileOp::Set { id, from_lease } => {
                        *self.write_rw(&self.temp_profile_name) = Some((id.clone(), *from_lease));
                    }
                }
                let updates_base = self.txn_updates_base_profile(
                    temp_profile_op,
                    persist_state_updates,
                    delete_profile_id,
                    target_state_key,
                );
                let committed_base_sync_seq = updates_base.then(|| {
                    self.base_profile_sync_seq
                        .fetch_add(1, Ordering::SeqCst)
                        .wrapping_add(1)
                });
                let new_epoch = {
                    let mut active_guard = self.write_rw(&self.active_profile);
                    *active_guard = committed_profile.clone();
                    self.active_profile_replace_seq
                        .fetch_add(1, Ordering::SeqCst);
                    self.profile_commit_epoch
                        .fetch_add(1, Ordering::SeqCst)
                        .saturating_add(1)
                };
                drop(_guard);
                self.publish_committed_profile_unlocked(
                    committed_profile,
                    temp_profile_op,
                    persist_state_updates,
                    delete_profile_id,
                    target_state_key,
                    emit_signal,
                    new_epoch,
                    None,
                    committed_base_sync_seq,
                );
            }
            return ApplyOutcome::Committed;
        }

        if !self.is_vendor_unsupported() && journal_tx_guard.is_none() {
            match self.begin_durable_profile_journal_intent(&committed_profile.id) {
                Some(jg) => {
                    *journal_tx_guard = Some(jg);
                }
                None => {
                    warn!(
                        profile_id = %committed_profile.id,
                        "Profile apply blocked: durable TxJournal intent write failed before hardware dispatch"
                    );
                    return ApplyOutcome::Failed;
                }
            }
        }

        let tx_id = self
            .next_profile_tx_id
            .fetch_add(1, Ordering::SeqCst)
            .saturating_add(1);
        let _tx_guard = InFlightTxGuard::enter(self, tx_id);
        let (has_start, has_end, has_type, has_prof, has_prio) = {
            let s = self.read_rw(&self.settings);
            let cfg_start = if self.has_persisted_config.load(Ordering::Acquire) {
                s.charge_start_threshold
            } else {
                None
            };
            let cfg_end = if self.has_persisted_config.load(Ordering::Acquire) {
                s.charge_end_threshold
            } else {
                None
            };
            let cfg_type = if self.has_persisted_config.load(Ordering::Acquire) {
                s.charge_type.as_deref()
            } else {
                None
            };
            let cfg_prof = if self.has_persisted_config.load(Ordering::Acquire) {
                s.charging_profile.as_deref()
            } else {
                None
            };
            let cfg_prio = if self.has_persisted_config.load(Ordering::Acquire) {
                s.charging_priority.as_deref()
            } else {
                None
            };
            (
                committed_profile
                    .charging
                    .start_threshold
                    .or(cfg_start)
                    .is_some(),
                committed_profile
                    .charging
                    .end_threshold
                    .or(cfg_end)
                    .is_some(),
                committed_profile.charging.charge_type.is_some() || cfg_type.is_some(),
                committed_profile
                    .charging
                    .charging_profile
                    .as_deref()
                    .or(cfg_prof)
                    .is_some(),
                committed_profile
                    .charging
                    .charging_priority
                    .as_deref()
                    .or(cfg_prio)
                    .is_some(),
            )
        };
        let _chg_start_guard = has_start.then(|| {
            super::ChargingFieldInFlightGuard::enter(&self.charging_op_seq.start_threshold)
        });
        let _chg_end_guard = has_end
            .then(|| super::ChargingFieldInFlightGuard::enter(&self.charging_op_seq.end_threshold));
        let _chg_type_guard = has_type
            .then(|| super::ChargingFieldInFlightGuard::enter(&self.charging_op_seq.charge_type));
        let _chg_prof_guard = has_prof.then(|| {
            super::ChargingFieldInFlightGuard::enter(&self.charging_op_seq.charging_profile)
        });
        let _chg_prio_guard = has_prio.then(|| {
            super::ChargingFieldInFlightGuard::enter(&self.charging_op_seq.charging_priority)
        });
        let start_epoch = self.profile_commit_epoch.load(Ordering::SeqCst);

        let mut undo = TxUndo::default();

        let target_odm_code = match profile.odm_profile_name {
            Some(ref odm_name)
                if self.platform.is_available()
                    && self.capabilities.perf_profiles_available > 0 =>
            {
                let Some(code) = self.resolve_odm_profile_code(odm_name) else {
                    warn!(
                        profile_id = %profile.id,
                        odm = %odm_name,
                        "Profile apply failed: unknown ODM profile name"
                    );
                    return ApplyOutcome::Failed;
                };
                undo.hw_odm_prev = match self.read_pre_tx_odm_baseline(tx_id) {
                    Ok(cur) => cur,
                    Err(err) => {
                        warn!(
                            profile_id = %profile.id,
                            error = ?err,
                            "Profile apply failed: could not read current ODM profile"
                        );
                        return ApplyOutcome::Failed;
                    }
                };
                Some(code)
            }
            _ => None,
        };

        let mut target_tdps: Vec<i32> = Vec::new();
        let has_tdps = !profile.odm_power_limits.is_empty()
            && self.platform.is_available()
            && self.capabilities.tdp_channels > 0;
        if has_tdps {
            if profile.odm_power_limits.len() > self.capabilities.tdp_channels {
                warn!(
                    profile_id = %profile.id,
                    requested = profile.odm_power_limits.len(),
                    available = self.capabilities.tdp_channels,
                    "Profile apply failed: too many TDP channels"
                );
                return ApplyOutcome::Failed;
            }
            for (idx, &watts) in profile.odm_power_limits.iter().enumerate() {
                let Ok(w_i32) = i32::try_from(watts) else {
                    warn!(
                        profile_id = %profile.id,
                        channel = idx,
                        watts,
                        "Profile apply failed: TDP overflow"
                    );
                    return ApplyOutcome::Failed;
                };
                let Ok((min_w, max_w)) = self.platform.read_tdp_limits(idx) else {
                    warn!(
                        profile_id = %profile.id,
                        channel = idx,
                        "Profile apply failed: read_tdp_limits error"
                    );
                    return ApplyOutcome::Failed;
                };
                if !(min_w..=max_w).contains(&w_i32) {
                    warn!(
                        profile_id = %profile.id,
                        channel = idx,
                        watts = w_i32,
                        min_w,
                        max_w,
                        "Profile apply failed: TDP outside hardware bounds"
                    );
                    return ApplyOutcome::Failed;
                }
                let Ok(cur_w) = self.read_pre_tx_tdp_baseline(tx_id, idx) else {
                    warn!(
                        profile_id = %profile.id,
                        channel = idx,
                        "Profile apply failed: read_tdp error"
                    );
                    return ApplyOutcome::Failed;
                };
                undo.prev_tdps.push(Some(cur_w));
                target_tdps.push(w_i32);
            }
            if target_odm_code.is_some() {
                for idx in profile.odm_power_limits.len()..self.capabilities.tdp_channels {
                    let Ok(cur_w) = self.read_pre_tx_tdp_baseline(tx_id, idx) else {
                        return ApplyOutcome::Failed;
                    };
                    undo.prev_tdps.push(Some(cur_w));
                }
            }
        } else if target_odm_code.is_some()
            && self.platform.is_available()
            && self.capabilities.tdp_channels > 0
        {
            for idx in 0..self.capabilities.tdp_channels {
                let Ok(cur_w) = self.read_pre_tx_tdp_baseline(tx_id, idx) else {
                    return ApplyOutcome::Failed;
                };
                undo.prev_tdps.push(Some(cur_w));
            }
        }

        if committed_profile.cpu.max_temp_c.is_some() && self.platform.is_available() {
            undo.prev_tcc_offset = self.snapshot_unmanaged_tcc_baseline(tx_id);
        }

        if committed_profile.nvidia_dynamic_boost_w.is_some() {
            undo.prev_dynamic_boost_w = self.snapshot_unmanaged_dynamic_boost_baseline(tx_id);
        }

        undo.pre_brightness_direct_commit_seq =
            self.brightness_direct_commit_seq.load(Ordering::SeqCst);
        undo.prev_brightness = profile
            .display
            .use_brightness
            .then(|| self.snapshot_unmanaged_brightness_baseline(tx_id))
            .flatten();
        undo.pre_webcam_direct_commit_seq = self.webcam_direct_commit_seq.load(Ordering::SeqCst);
        undo.prev_webcam = profile
            .webcam
            .use_status
            .then(|| self.snapshot_unmanaged_webcam_baseline(tx_id))
            .flatten();

        let txn_lifecycle_ok = || -> bool {
            if allow_during_resume {
                self.allows_runtime_resume_reconcile()
            } else {
                self.allows_runtime_mutation()
            }
        };
        if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
            return ApplyOutcome::Failed;
        }

        // Phase 1: Reversible CPU writes FIRST (`M8-PROD-04`).
        // Snapshot the power-device revision and effective mode before Phase 1 so any
        // concurrent update during Phases 1-3 remains pending for the reconciler.
        *hw_dispatched = true;
        if self.expire_due_power_requests() {
            self.notify_power_event();
        }
        let phase1_effective = self
            .current_decision_state_for(self.detect_physical_power_source())
            .effective;
        let _phase1_pd_rev = self.power_devices.revision();
        let pre_phase1_cpu_seq = self.cpu_write_seq.load(Ordering::SeqCst);
        let cpu_res = match self.apply_cpu_settings_deferred_rollback(profile, Some(tx_id)) {
            Ok(res) => res,
            Err((err, partial_rb)) => {
                undo.cpu_rollback = partial_rb;
                warn!(
                    profile_id = %profile.id,
                    error = %err,
                    "Profile apply failed: apply_cpu_settings error"
                );
                if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
                    return self.abort_apply_on_live_hw_abort(undo, start_epoch, rollback_failed);
                }
                if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                    if matches!(
                        self.reconcile_latest_recording(undo, rollback_failed),
                        ApplyOutcome::Failed
                    ) {
                        warn!(profile_id = %profile.id, "reconcile_to_latest_committed failed after CPU error");
                    }
                    return ApplyOutcome::Failed;
                }
                if !self.rollback_tx(undo, Some(start_epoch)) {
                    *rollback_failed = true;
                    warn!(profile_id = %profile.id, "Profile transaction rollback reported incomplete CPU restoration");
                }
                return ApplyOutcome::Failed;
            }
        };
        undo.cpu_rollback = cpu_res.rollback;
        let mut cpu_managed_paths = cpu_res.managed_paths;
        let mut restored_unmanaged_cpu_paths: std::collections::HashSet<std::path::PathBuf> =
            std::collections::HashSet::new();
        let mut cpu_fully_applied = cpu_res.fully_applied;
        let post_phase1_cpu_seq = pre_phase1_cpu_seq.wrapping_add(cpu_res.own_write_seq_bumps);

        if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
            return self.abort_apply_on_live_hw_abort(undo, start_epoch, rollback_failed);
        }
        if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
            return self.reconcile_latest_recording(undo, rollback_failed);
        }

        // Phase 2: ODM + TDP with readback verification.
        let hw_odm_prev_present = undo.hw_odm_prev.is_some();
        let mut post_phase2_odm_seq = self.odm_write_seq.load(Ordering::SeqCst);
        let mut pre_odm_tdp_seq = self.tdp_write_seq.load(Ordering::SeqCst);
        let mut own_post_odm_tdp_writes: u64 = 0;
        let odm_write_verified = |code: i32, verify_readback: bool| -> (bool, bool) {
            self.odm_write_seq.fetch_add(1, Ordering::SeqCst);
            let res = self.platform.set_perf_profile(code);
            self.odm_write_seq.fetch_add(1, Ordering::SeqCst);
            let wrote_odm = !matches!(
                res,
                Err(PlatformError::Unsupported(_) | PlatformError::InvalidArgument(_))
            );
            if res.is_err() {
                return (false, wrote_odm);
            }
            if verify_readback {
                let ok = !self.cooler_suspending.load(Ordering::SeqCst)
                    && !self.is_ec_poisoned()
                    && matches!(self.platform.read_perf_profile(), Ok(actual) if actual == code);
                return (ok, wrote_odm);
            }
            (true, wrote_odm)
        };

        if target_odm_code.is_some() && has_tdps && !hw_odm_prev_present {
            for (idx, &w) in target_tdps.iter().enumerate() {
                if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
                    return self.abort_apply_on_live_hw_abort(undo, start_epoch, rollback_failed);
                }
                if let Some(prev_w) = undo.prev_tdps[idx] {
                    self.record_in_flight_tdp_baseline(tx_id, idx, prev_w);
                }
                self.tdp_write_seq.fetch_add(1, Ordering::SeqCst);
                let set_res = self.platform.set_tdp(idx, w);
                let set_ok = set_res.is_ok();
                self.tdp_write_seq.fetch_add(1, Ordering::SeqCst);
                if !matches!(
                    set_res,
                    Err(ucc_hardware::PlatformError::Unsupported(_)
                        | ucc_hardware::PlatformError::InvalidArgument(_))
                ) {
                    undo.tdps_written = idx + 1;
                }
                if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
                    return self.abort_apply_on_live_hw_abort(undo, start_epoch, rollback_failed);
                }
                if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                    if set_ok {
                        return self.reconcile_latest_recording(undo, rollback_failed);
                    }
                    if matches!(
                        self.reconcile_latest_recording(undo, rollback_failed),
                        ApplyOutcome::Failed
                    ) {
                        warn!(profile_id = %profile.id, "reconcile_to_latest_committed failed after superseded TDP error");
                    }
                    return ApplyOutcome::Failed;
                }
                let readback = set_ok.then(|| self.platform.read_tdp(idx));
                if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
                    return self.abort_apply_on_live_hw_abort(undo, start_epoch, rollback_failed);
                }
                if !matches!(readback, Some(Ok(actual)) if actual == w) {
                    warn!(
                        profile_id = %profile.id,
                        channel = idx,
                        target_w = w,
                        set_ok,
                        error = ?set_res.as_ref().err(),
                        readback = ?readback,
                        "Profile apply failed: pre-ODM TDP write or readback mismatch"
                    );
                    if !self.rollback_tx(undo, Some(start_epoch)) {
                        *rollback_failed = true;
                        warn!(profile_id = %profile.id, "Profile transaction rollback reported incomplete restoration");
                    }
                    return ApplyOutcome::Failed;
                }
            }

            if let Some(code) = target_odm_code {
                if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
                    return self.abort_apply_on_live_hw_abort(undo, start_epoch, rollback_failed);
                }
                for (i, slot) in undo.prev_tdps.iter().enumerate() {
                    if let Some(w) = *slot {
                        self.record_in_flight_tdp_baseline(tx_id, i, w);
                    }
                }
                pre_odm_tdp_seq = self.tdp_write_seq.load(Ordering::SeqCst);
                own_post_odm_tdp_writes = 0;
                let pre_odm_seq = self.odm_write_seq.load(Ordering::SeqCst);
                let (odm_ok, odm_wrote) = odm_write_verified(code, hw_odm_prev_present);
                post_phase2_odm_seq = pre_odm_seq.wrapping_add(2);
                if odm_wrote {
                    undo.wrote_odm = true;
                    undo.tdps_written = undo.prev_tdps.len();
                }
                if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
                    return self.abort_apply_on_live_hw_abort(undo, start_epoch, rollback_failed);
                }
                if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                    if odm_ok {
                        return self.reconcile_latest_recording(undo, rollback_failed);
                    }
                    if matches!(
                        self.reconcile_latest_recording(undo, rollback_failed),
                        ApplyOutcome::Failed
                    ) {
                        warn!(profile_id = %profile.id, "reconcile_to_latest_committed failed after superseded ODM error");
                    }
                    return ApplyOutcome::Failed;
                }
                if !odm_ok {
                    warn!(
                        profile_id = %profile.id,
                        code,
                        "Profile apply failed: ODM profile write mismatch (no prior ODM)"
                    );
                    if !self.rollback_tx(undo, Some(start_epoch)) {
                        *rollback_failed = true;
                        warn!(profile_id = %profile.id, "Profile transaction rollback reported incomplete restoration");
                    }
                    return ApplyOutcome::Failed;
                }

                for (idx, &w) in target_tdps.iter().enumerate() {
                    if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
                        return self.abort_apply_on_live_hw_abort(
                            undo,
                            start_epoch,
                            rollback_failed,
                        );
                    }
                    if let Some(prev_w) = undo.prev_tdps[idx] {
                        self.record_in_flight_tdp_baseline(tx_id, idx, prev_w);
                        own_post_odm_tdp_writes = own_post_odm_tdp_writes.wrapping_add(1);
                    }
                    self.tdp_write_seq.fetch_add(1, Ordering::SeqCst);
                    own_post_odm_tdp_writes = own_post_odm_tdp_writes.wrapping_add(1);
                    let set_res = self.platform.set_tdp(idx, w);
                    let set_ok = set_res.is_ok();
                    self.tdp_write_seq.fetch_add(1, Ordering::SeqCst);
                    own_post_odm_tdp_writes = own_post_odm_tdp_writes.wrapping_add(1);
                    if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
                        return self.abort_apply_on_live_hw_abort(
                            undo,
                            start_epoch,
                            rollback_failed,
                        );
                    }
                    if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                        if set_ok {
                            return self.reconcile_latest_recording(undo, rollback_failed);
                        }
                        if matches!(
                            self.reconcile_latest_recording(undo, rollback_failed),
                            ApplyOutcome::Failed
                        ) {
                            warn!(profile_id = %profile.id, "reconcile_to_latest_committed failed after superseded post-ODM TDP error");
                        }
                        return ApplyOutcome::Failed;
                    }
                    let readback = set_ok.then(|| self.platform.read_tdp(idx));
                    if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
                        return self.abort_apply_on_live_hw_abort(
                            undo,
                            start_epoch,
                            rollback_failed,
                        );
                    }
                    if !matches!(readback, Some(Ok(actual)) if actual == w) {
                        warn!(
                            profile_id = %profile.id,
                            channel = idx,
                            target_w = w,
                            set_ok,
                            error = ?set_res.as_ref().err(),
                            readback = ?readback,
                            "Profile apply failed: post-ODM TDP write or readback mismatch"
                        );
                        if !self.rollback_tx(undo, Some(start_epoch)) {
                            *rollback_failed = true;
                            warn!(profile_id = %profile.id, "Profile transaction rollback reported incomplete restoration");
                        }
                        return ApplyOutcome::Failed;
                    }
                }
            }
        } else {
            if let Some(code) = target_odm_code {
                if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
                    return self.abort_apply_on_live_hw_abort(undo, start_epoch, rollback_failed);
                }
                if let Some(prev_code) = undo.hw_odm_prev {
                    self.record_in_flight_odm_baseline(tx_id, prev_code);
                }
                for (i, slot) in undo.prev_tdps.iter().enumerate() {
                    if let Some(w) = *slot {
                        self.record_in_flight_tdp_baseline(tx_id, i, w);
                    }
                }
                pre_odm_tdp_seq = self.tdp_write_seq.load(Ordering::SeqCst);
                own_post_odm_tdp_writes = 0;
                let pre_odm_seq = self.odm_write_seq.load(Ordering::SeqCst);
                let (odm_ok, odm_wrote) = odm_write_verified(code, hw_odm_prev_present);
                post_phase2_odm_seq = pre_odm_seq.wrapping_add(2);
                if odm_wrote {
                    undo.wrote_odm = true;
                    undo.tdps_written = undo.prev_tdps.len();
                }
                if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
                    return self.abort_apply_on_live_hw_abort(undo, start_epoch, rollback_failed);
                }
                if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                    if odm_ok {
                        return self.reconcile_latest_recording(undo, rollback_failed);
                    }
                    if matches!(
                        self.reconcile_latest_recording(undo, rollback_failed),
                        ApplyOutcome::Failed
                    ) {
                        warn!(profile_id = %profile.id, "reconcile_to_latest_committed failed after superseded ODM error");
                    }
                    return ApplyOutcome::Failed;
                }
                if !odm_ok {
                    warn!(
                        profile_id = %profile.id,
                        code,
                        "Profile apply failed: ODM profile write or readback mismatch"
                    );
                    if !self.rollback_tx(undo, Some(start_epoch)) {
                        *rollback_failed = true;
                        warn!(profile_id = %profile.id, "Profile transaction rollback reported incomplete restoration");
                    }
                    return ApplyOutcome::Failed;
                }
            }

            if has_tdps {
                for (idx, &w) in target_tdps.iter().enumerate() {
                    if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
                        return self.abort_apply_on_live_hw_abort(
                            undo,
                            start_epoch,
                            rollback_failed,
                        );
                    }
                    if let Some(prev_w) = undo.prev_tdps[idx] {
                        self.record_in_flight_tdp_baseline(tx_id, idx, prev_w);
                        own_post_odm_tdp_writes = own_post_odm_tdp_writes.wrapping_add(1);
                    }
                    self.tdp_write_seq.fetch_add(1, Ordering::SeqCst);
                    own_post_odm_tdp_writes = own_post_odm_tdp_writes.wrapping_add(1);
                    let set_res = self.platform.set_tdp(idx, w);
                    let set_ok = set_res.is_ok();
                    self.tdp_write_seq.fetch_add(1, Ordering::SeqCst);
                    own_post_odm_tdp_writes = own_post_odm_tdp_writes.wrapping_add(1);
                    if !undo.wrote_odm
                        && !matches!(
                            set_res,
                            Err(ucc_hardware::PlatformError::Unsupported(_)
                                | ucc_hardware::PlatformError::InvalidArgument(_))
                        )
                    {
                        undo.tdps_written = idx + 1;
                    }
                    if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
                        return self.abort_apply_on_live_hw_abort(
                            undo,
                            start_epoch,
                            rollback_failed,
                        );
                    }
                    if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                        if set_ok {
                            return self.reconcile_latest_recording(undo, rollback_failed);
                        }
                        if matches!(
                            self.reconcile_latest_recording(undo, rollback_failed),
                            ApplyOutcome::Failed
                        ) {
                            warn!(profile_id = %profile.id, "reconcile_to_latest_committed failed after superseded TDP error");
                        }
                        return ApplyOutcome::Failed;
                    }
                    let readback = set_ok.then(|| self.platform.read_tdp(idx));
                    if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
                        return self.abort_apply_on_live_hw_abort(
                            undo,
                            start_epoch,
                            rollback_failed,
                        );
                    }
                    if !matches!(readback, Some(Ok(actual)) if actual == w) {
                        warn!(
                            profile_id = %profile.id,
                            channel = idx,
                            target_w = w,
                            set_ok,
                            error = ?set_res.as_ref().err(),
                            readback = ?readback,
                            "Profile apply failed: TDP write or readback mismatch"
                        );
                        if !self.rollback_tx(undo, Some(start_epoch)) {
                            *rollback_failed = true;
                            warn!(profile_id = %profile.id, "Profile transaction rollback reported incomplete restoration");
                        }
                        return ApplyOutcome::Failed;
                    }
                }
            }
        }

        let post_phase2_tdp_seq = pre_odm_tdp_seq.wrapping_add(own_post_odm_tdp_writes);
        if has_tdps || undo.wrote_odm {
            undo.tdps_written = if undo.wrote_odm {
                undo.prev_tdps.len()
            } else {
                target_tdps.len()
            };
        }

        if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
            return self.abort_apply_on_live_hw_abort(undo, start_epoch, rollback_failed);
        }
        if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
            return self.reconcile_latest_recording(undo, rollback_failed);
        }

        // Phase 2b: CPU TCC offset (`profile.cpu.max_temp_c`, 80..=105 C -> offset 25..=0)
        let mut applied_tcc: Option<u8> = None;
        let mut post_phase2_tcc_seq = self.tcc_write_seq.load(Ordering::SeqCst);
        if let Some(max_temp_c) = committed_profile.cpu.max_temp_c {
            if self.platform.is_available() {
                if let Some(prev_tcc) = undo.prev_tcc_offset {
                    self.record_in_flight_tcc_baseline(tx_id, prev_tcc);
                }
                let offset = 105u8.saturating_sub(max_temp_c);
                let pre_tcc_seq = self.tcc_write_seq.load(Ordering::SeqCst);
                let tcc_res = self.set_tcc_offset_tracked(offset);
                post_phase2_tcc_seq = pre_tcc_seq.wrapping_add(2);
                match tcc_res {
                    Ok(()) => {
                        undo.wrote_tcc = true;
                        applied_tcc = Some(offset);
                        debug!(
                            profile_id = %profile.id,
                            max_temp_c,
                            offset,
                            "Applied CPU TCC offset"
                        );
                    }
                    Err(PlatformError::Unsupported(reason)) => {
                        debug!(
                            profile_id = %profile.id,
                            max_temp_c,
                            reason,
                            "Skipping CPU TCC offset (unsupported)"
                        );
                    }
                    Err(err) => {
                        if !matches!(
                            err,
                            PlatformError::Unsupported(_) | PlatformError::InvalidArgument(_)
                        ) && undo.prev_tcc_offset.is_some()
                        {
                            undo.wrote_tcc = true;
                        }
                        if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
                            return self.abort_apply_on_live_hw_abort(
                                undo,
                                start_epoch,
                                rollback_failed,
                            );
                        }
                        if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                            if matches!(
                                self.reconcile_latest_recording(undo, rollback_failed),
                                ApplyOutcome::Failed
                            ) {
                                warn!(profile_id = %profile.id, "reconcile_to_latest_committed failed after TCC error");
                            }
                            return ApplyOutcome::Failed;
                        }
                        warn!(
                            profile_id = %profile.id,
                            max_temp_c,
                            offset,
                            error = %err,
                            "Profile apply failed: set_tcc_offset error"
                        );
                        if !self.rollback_tx(undo, Some(start_epoch)) {
                            *rollback_failed = true;
                            warn!(profile_id = %profile.id, "Profile transaction rollback reported incomplete restoration");
                        }
                        return ApplyOutcome::Failed;
                    }
                }
            }
        }

        if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
            return self.abort_apply_on_live_hw_abort(undo, start_epoch, rollback_failed);
        }
        if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
            return self.reconcile_latest_recording(undo, rollback_failed);
        }

        // Phase 2c: Display brightness & Webcam
        let mut applied_brightness: Option<i32> = None;
        let mut post_phase2_brightness_seq = self.brightness_write_seq.load(Ordering::SeqCst);
        if profile.display.use_brightness && self.discover_backlight_device().is_some() {
            let mut br_baseline_recorded = undo.prev_brightness.is_none();
            for attempt in 0..4 {
                if attempt > 0 {
                    undo.pre_brightness_direct_commit_seq =
                        self.brightness_direct_commit_seq.load(Ordering::SeqCst);
                    undo.prev_brightness = self.snapshot_unmanaged_brightness_baseline(tx_id);
                }
                let Some(prev_br) = undo.prev_brightness else {
                    br_baseline_recorded = true;
                    break;
                };
                if self.record_in_flight_brightness_baseline(
                    tx_id,
                    prev_br,
                    undo.pre_brightness_direct_commit_seq,
                ) {
                    br_baseline_recorded = true;
                    break;
                }
            }
            if !br_baseline_recorded {
                if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
                    return self.abort_apply_on_live_hw_abort(undo, start_epoch, rollback_failed);
                }
                if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                    if matches!(
                        self.reconcile_latest_recording(undo, rollback_failed),
                        ApplyOutcome::Failed
                    ) {
                        warn!(profile_id = %profile.id, "Profile reconciliation after brightness baseline race reported incomplete restoration");
                    }
                    return ApplyOutcome::Failed;
                }
                if !self.rollback_tx(undo, Some(start_epoch)) {
                    *rollback_failed = true;
                    warn!(profile_id = %profile.id, "Profile transaction rollback after brightness baseline race reported incomplete restoration");
                }
                return ApplyOutcome::Failed;
            }
            let pre_brightness_seq = self.brightness_write_seq.load(Ordering::SeqCst);
            let (br_ok, br_own_writes) =
                self.set_display_brightness_internal_counted(profile.display.brightness, false);
            post_phase2_brightness_seq = pre_brightness_seq.wrapping_add(br_own_writes);
            if !br_ok {
                undo.wrote_brightness = br_own_writes > 0;
                if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
                    return self.abort_apply_on_live_hw_abort(undo, start_epoch, rollback_failed);
                }
                warn!(
                    profile_id = %profile.id,
                    brightness = profile.display.brightness,
                    "Profile apply failed: display brightness write failed"
                );
                if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                    if matches!(
                        self.reconcile_latest_recording(undo, rollback_failed),
                        ApplyOutcome::Failed
                    ) {
                        warn!(profile_id = %profile.id, "Profile reconciliation after display brightness failure reported incomplete restoration");
                    }
                    return ApplyOutcome::Failed;
                }
                if !self.rollback_tx(undo, Some(start_epoch)) {
                    *rollback_failed = true;
                    warn!(profile_id = %profile.id, "Profile transaction rollback reported incomplete restoration");
                }
                return ApplyOutcome::Failed;
            }
            undo.wrote_brightness = true;
            applied_brightness = Some(profile.display.brightness);
        }
        if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
            return self.abort_apply_on_live_hw_abort(undo, start_epoch, rollback_failed);
        }
        let mut applied_webcam: Option<bool> = None;
        let mut post_phase2_webcam_seq = self.webcam_write_seq.load(Ordering::SeqCst);
        if profile.webcam.use_status && self.webcam_sw_available_impl() {
            let mut wc_baseline_recorded = undo.prev_webcam.is_none();
            for attempt in 0..4 {
                if attempt > 0 {
                    undo.pre_webcam_direct_commit_seq =
                        self.webcam_direct_commit_seq.load(Ordering::SeqCst);
                    undo.prev_webcam = self.snapshot_unmanaged_webcam_baseline(tx_id);
                }
                let Some(prev_wc) = undo.prev_webcam else {
                    wc_baseline_recorded = true;
                    break;
                };
                if self.record_in_flight_webcam_baseline(
                    tx_id,
                    prev_wc,
                    undo.pre_webcam_direct_commit_seq,
                ) {
                    wc_baseline_recorded = true;
                    break;
                }
            }
            if !wc_baseline_recorded {
                if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
                    return self.abort_apply_on_live_hw_abort(undo, start_epoch, rollback_failed);
                }
                if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                    if matches!(
                        self.reconcile_latest_recording(undo, rollback_failed),
                        ApplyOutcome::Failed
                    ) {
                        warn!(profile_id = %profile.id, "Profile reconciliation after webcam baseline race reported incomplete restoration");
                    }
                    return ApplyOutcome::Failed;
                }
                if !self.rollback_tx(undo, Some(start_epoch)) {
                    *rollback_failed = true;
                    warn!(profile_id = %profile.id, "Profile transaction rollback after webcam baseline race reported incomplete restoration");
                }
                return ApplyOutcome::Failed;
            }
            let pre_webcam_seq = self.webcam_write_seq.load(Ordering::SeqCst);
            let (wc_ok, wc_wrote_hw) = self.set_webcam_tracked(profile.webcam.status);
            if wc_wrote_hw && undo.prev_webcam.is_some() {
                undo.wrote_webcam = true;
            }
            if !wc_ok {
                if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
                    return self.abort_apply_on_live_hw_abort(undo, start_epoch, rollback_failed);
                }
                warn!(
                    profile_id = %profile.id,
                    status = profile.webcam.status,
                    "Profile apply failed: webcam switch write failed"
                );
                if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                    if matches!(
                        self.reconcile_latest_recording(undo, rollback_failed),
                        ApplyOutcome::Failed
                    ) {
                        warn!(profile_id = %profile.id, "Profile reconciliation after webcam failure reported incomplete restoration");
                    }
                    return ApplyOutcome::Failed;
                }
                if !self.rollback_tx(undo, Some(start_epoch)) {
                    *rollback_failed = true;
                    warn!(profile_id = %profile.id, "Profile transaction rollback reported incomplete restoration");
                }
                return ApplyOutcome::Failed;
            }
            post_phase2_webcam_seq = pre_webcam_seq.wrapping_add(2);
            undo.wrote_webcam = true;
            applied_webcam = Some(profile.webcam.status);
        }

        if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
            return self.abort_apply_on_live_hw_abort(undo, start_epoch, rollback_failed);
        }

        // Phase 2d: Charging settings
        let pre_phase2_charging_seq = self.charging_write_seq.load(Ordering::SeqCst);
        let post_phase2_charging_seq = match self.apply_charging_settings_checked(
            committed_profile,
            Some(tx_id),
            super::charging::ChargingSkipMask::default(),
        ) {
            Ok(rb) => {
                let own_bumps = rb.own_write_seq_bumps;
                undo.charging_rb = Some(rb);
                pre_phase2_charging_seq.wrapping_add(own_bumps)
            }
            Err(partial_rb) => {
                undo.charging_rb = Some(*partial_rb);
                if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
                    return self.abort_apply_on_live_hw_abort(undo, start_epoch, rollback_failed);
                }
                if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                    if matches!(
                        self.reconcile_latest_recording(undo, rollback_failed),
                        ApplyOutcome::Failed
                    ) {
                        warn!(profile_id = %profile.id, "reconcile_to_latest_committed failed after charging error");
                    }
                    return ApplyOutcome::Failed;
                }
                warn!(
                    profile_id = %profile.id,
                    "Profile apply failed: charging settings write failed"
                );
                if !self.rollback_tx(undo, Some(start_epoch)) {
                    *rollback_failed = true;
                    warn!(profile_id = %profile.id, "Profile transaction rollback reported incomplete restoration");
                }
                return ApplyOutcome::Failed;
            }
        };

        let mut post_phase2_ctgp_seq = self.ctgp_write_seq.load(Ordering::SeqCst);
        let prev_active_had_ctgp = self
            .read_rw(&self.active_profile)
            .nvidia_ctgp_offset
            .is_some();
        let target_ctgp_offset = committed_profile
            .nvidia_ctgp_offset
            .or_else(|| prev_active_had_ctgp.then_some(0));

        undo.pre_ctgp_commit_seq = self.ctgp_commit_seq.load(Ordering::SeqCst);
        undo.prev_ctgp =
            target_ctgp_offset.and_then(|_| self.snapshot_unmanaged_ctgp_baseline(tx_id));

        if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
            return self.abort_apply_on_live_hw_abort(undo, start_epoch, rollback_failed);
        }
        if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
            return self.reconcile_latest_recording(undo, rollback_failed);
        }

        // Phase 2e: NVIDIA cTGP (also reset to 0 when transitioning Some(X) -> None)
        let mut applied_ctgp: Option<i32> = None;
        if let Some(offset) = target_ctgp_offset {
            if !self.is_vendor_unsupported()
                && !ucc_config::is_read_only_preview()
                && self.has_ctgp_controller()
            {
                let mut recorded_baseline = false;
                for attempt in 0..4 {
                    if attempt > 0 {
                        undo.pre_ctgp_commit_seq = self.ctgp_commit_seq.load(Ordering::SeqCst);
                        undo.prev_ctgp = self.snapshot_unmanaged_ctgp_baseline(tx_id);
                    }
                    let Some(base) = undo.prev_ctgp else {
                        break;
                    };
                    if self.record_in_flight_ctgp_baseline(tx_id, base, undo.pre_ctgp_commit_seq) {
                        recorded_baseline = true;
                        break;
                    }
                }
                if !recorded_baseline {
                    if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
                        return self.abort_apply_on_live_hw_abort(
                            undo,
                            start_epoch,
                            rollback_failed,
                        );
                    }
                    if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                        if matches!(
                            self.reconcile_latest_recording(undo, rollback_failed),
                            ApplyOutcome::Failed
                        ) {
                            warn!(profile_id = %profile.id, "reconcile_to_latest_committed failed after cTGP baseline error");
                        }
                        return ApplyOutcome::Failed;
                    }
                    warn!(
                        profile_id = %profile.id,
                        offset,
                        "Profile apply failed: cTGP baseline unavailable or contended"
                    );
                    if !self.rollback_tx(undo, Some(start_epoch)) {
                        *rollback_failed = true;
                        warn!(profile_id = %profile.id, "Profile transaction rollback reported incomplete restoration");
                    }
                    return ApplyOutcome::Failed;
                }
                let pre_ctgp_seq = self.ctgp_write_seq.load(Ordering::SeqCst);
                if let Some(actual_offset) = self.set_nvidia_power_offset_for_profile_tx(offset) {
                    post_phase2_ctgp_seq = pre_ctgp_seq.wrapping_add(2);
                    undo.wrote_ctgp = true;
                    applied_ctgp = Some(actual_offset);
                } else {
                    undo.wrote_ctgp = undo.prev_ctgp.is_some();
                    if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
                        return self.abort_apply_on_live_hw_abort(
                            undo,
                            start_epoch,
                            rollback_failed,
                        );
                    }
                    if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                        if matches!(
                            self.reconcile_latest_recording(undo, rollback_failed),
                            ApplyOutcome::Failed
                        ) {
                            warn!(profile_id = %profile.id, "reconcile_to_latest_committed failed after cTGP error");
                        }
                        return ApplyOutcome::Failed;
                    }
                    warn!(profile_id = %profile.id, offset, "Profile apply failed: cTGP offset write failed");
                    if !self.rollback_tx(undo, Some(start_epoch)) {
                        *rollback_failed = true;
                        warn!(profile_id = %profile.id, "Profile transaction rollback reported incomplete restoration");
                    }
                    return ApplyOutcome::Failed;
                }
            }
        }

        if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
            return self.abort_apply_on_live_hw_abort(undo, start_epoch, rollback_failed);
        }
        if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
            return self.reconcile_latest_recording(undo, rollback_failed);
        }

        // Phase 2f: NVIDIA Dynamic Boost (0..=25 W, graceful skip on Unsupported)
        let mut applied_dynamic_boost: Option<u8> = None;
        let mut post_phase2_dynamic_boost_seq = self.dynamic_boost_write_seq.load(Ordering::SeqCst);
        if let Some(watts) = committed_profile.nvidia_dynamic_boost_w {
            if !self.is_vendor_unsupported() && !ucc_config::is_read_only_preview() {
                if let Some(prev_db) = undo.prev_dynamic_boost_w {
                    self.record_in_flight_dynamic_boost_baseline(tx_id, prev_db);
                }
                let pre_db_seq = self.dynamic_boost_write_seq.load(Ordering::SeqCst);
                let db_res = self.apply_platform_dynamic_boost(watts);
                if watts <= 25 {
                    post_phase2_dynamic_boost_seq = pre_db_seq.wrapping_add(2);
                }
                match db_res {
                    Ok(()) => {
                        undo.wrote_dynamic_boost = true;
                        applied_dynamic_boost = Some(watts);
                        debug!(
                            profile_id = %profile.id,
                            watts,
                            "Applied NVIDIA Dynamic Boost"
                        );
                    }
                    Err(PlatformError::Unsupported(reason)) => {
                        debug!(
                            profile_id = %profile.id,
                            watts,
                            reason,
                            "Skipping NVIDIA Dynamic Boost (unsupported)"
                        );
                    }
                    Err(err) => {
                        if !matches!(
                            err,
                            PlatformError::Unsupported(_) | PlatformError::InvalidArgument(_)
                        ) && undo.prev_dynamic_boost_w.is_some()
                        {
                            undo.wrote_dynamic_boost = true;
                        }
                        if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
                            return self.abort_apply_on_live_hw_abort(
                                undo,
                                start_epoch,
                                rollback_failed,
                            );
                        }
                        if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                            if matches!(
                                self.reconcile_latest_recording(undo, rollback_failed),
                                ApplyOutcome::Failed
                            ) {
                                warn!(profile_id = %profile.id, "reconcile_to_latest_committed failed after Dynamic Boost error");
                            }
                            return ApplyOutcome::Failed;
                        }
                        warn!(
                            profile_id = %profile.id,
                            watts,
                            error = %err,
                            "Profile apply failed: NVIDIA Dynamic Boost write failed"
                        );
                        if !self.rollback_tx(undo, Some(start_epoch)) {
                            *rollback_failed = true;
                            warn!(profile_id = %profile.id, "Profile transaction rollback reported incomplete restoration");
                        }
                        return ApplyOutcome::Failed;
                    }
                }
            }
        }

        if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
            return self.abort_apply_on_live_hw_abort(undo, start_epoch, rollback_failed);
        }
        if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
            return self.reconcile_latest_recording(undo, rollback_failed);
        }

        // Phase 2g: Keyboard backlight
        let pre_phase2_kb_seq = self.kb_write_seq.load(Ordering::SeqCst);
        let mut kb_own_writes: u64 = 0;
        if Self::profile_has_keyboard(committed_profile) {
            undo.pre_kb_direct_commit_seq = self.kb_direct_commit_seq.load(Ordering::SeqCst);
            match self.apply_profile_keyboard(committed_profile, Some(tx_id), allow_during_resume) {
                Ok((applied, snap)) => {
                    let recorded_baseline = snap.is_some();
                    if let Some(s) = snap {
                        undo.prev_kb = Some(s);
                    }
                    undo.wrote_kb = applied;
                    if applied {
                        kb_own_writes = if recorded_baseline { 3 } else { 2 };
                    }
                }
                Err((wrote_hw, snap)) => {
                    if let Some(s) = snap {
                        undo.prev_kb = Some(s);
                    }
                    if wrote_hw {
                        undo.wrote_kb = true;
                    }
                    if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
                        return self.abort_apply_on_live_hw_abort(
                            undo,
                            start_epoch,
                            rollback_failed,
                        );
                    }
                    warn!(
                        profile_id = %profile.id,
                        "Profile apply failed: keyboard backlight hardware write error"
                    );
                    if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                        if matches!(
                            self.reconcile_latest_recording(undo, rollback_failed),
                            ApplyOutcome::Failed
                        ) {
                            warn!(profile_id = %profile.id, "Profile reconciliation after keyboard failure reported incomplete restoration");
                        }
                        return ApplyOutcome::Failed;
                    }
                    if !self.rollback_tx(undo, Some(start_epoch)) {
                        *rollback_failed = true;
                        warn!(profile_id = %profile.id, "Profile transaction rollback reported incomplete restoration");
                    }
                    return ApplyOutcome::Failed;
                }
            }
        }
        let mut post_phase2_kb_seq = pre_phase2_kb_seq.wrapping_add(kb_own_writes);

        if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
            return self.abort_apply_on_live_hw_abort(undo, start_epoch, rollback_failed);
        }
        if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
            return self.reconcile_latest_recording(undo, rollback_failed);
        }

        // Phase 3: Atomic commit under `hw_reconcile_lock`.
        // NEVER drop `guard` before completing rollback or reconciliation.
        {
            let guard = self.lock_mutex(&self.hw_reconcile_lock);
            if let Some(outcome) = self.check_phase3_abort_locked(
                allow_during_resume,
                &mut undo,
                start_epoch,
                rollback_failed,
                &guard,
            ) {
                return outcome;
            }
            if self.profile_commit_epoch.load(Ordering::SeqCst) != start_epoch {
                return self.reconcile_latest_locked_recording(&mut undo, &guard, rollback_failed);
            }

            let has_other_in_flight_tx = self.in_flight_profile_txs.load(Ordering::SeqCst) > 1;
            let managed_tdp_len = if has_tdps { target_tdps.len() } else { 0 };
            let mut rewrote_odm_in_phase3 = false;
            if let Some(outcome) = self.check_phase3_abort_locked(
                allow_during_resume,
                &mut undo,
                start_epoch,
                rollback_failed,
                &guard,
            ) {
                return outcome;
            }
            let mut expected_post_odm_tdp_seq =
                pre_odm_tdp_seq.wrapping_add(own_post_odm_tdp_writes);
            if let Some(code) = target_odm_code {
                let odm_dirty = self.odm_write_seq.load(Ordering::SeqCst) != post_phase2_odm_seq;
                let tdp_dirty_for_odm = managed_tdp_len < self.capabilities.tdp_channels
                    && self.tdp_write_seq.load(Ordering::SeqCst) != expected_post_odm_tdp_seq;
                if odm_dirty || tdp_dirty_for_odm {
                    let odm_ok = if !tdp_dirty_for_odm
                        && hw_odm_prev_present
                        && matches!(self.platform.read_perf_profile(), Ok(actual) if actual == code)
                    {
                        true
                    } else {
                        if let Some(outcome) = self.check_phase3_abort_locked(
                            allow_during_resume,
                            &mut undo,
                            start_epoch,
                            rollback_failed,
                            &guard,
                        ) {
                            return outcome;
                        }
                        expected_post_odm_tdp_seq = self.tdp_write_seq.load(Ordering::SeqCst);
                        let (ok, wrote_odm) = odm_write_verified(code, hw_odm_prev_present);
                        if wrote_odm {
                            rewrote_odm_in_phase3 = true;
                        }
                        ok
                    };
                    if !odm_ok {
                        warn!(
                            profile_id = %profile.id,
                            code,
                            "Phase 3 ODM re-verification failed; rolling back under hw_reconcile_lock"
                        );
                        return self.rollback_phase3_error_locked(
                            allow_during_resume,
                            &mut undo,
                            start_epoch,
                            rollback_failed,
                            &guard,
                        );
                    }
                }
            } else if has_other_in_flight_tx
                || self.odm_write_seq.load(Ordering::SeqCst) != post_phase2_odm_seq
            {
                if let Some(base_odm) = self.lookup_other_in_flight_odm(tx_id) {
                    let odm_ok = if matches!(self.platform.read_perf_profile(), Ok(actual) if actual == base_odm)
                    {
                        true
                    } else {
                        if let Some(outcome) = self.check_phase3_abort_locked(
                            allow_during_resume,
                            &mut undo,
                            start_epoch,
                            rollback_failed,
                            &guard,
                        ) {
                            return outcome;
                        }
                        let (ok, wrote_odm) = odm_write_verified(base_odm, true);
                        if wrote_odm {
                            rewrote_odm_in_phase3 = true;
                        }
                        ok
                    };
                    if !odm_ok {
                        warn!(
                            profile_id = %profile.id,
                            base_odm,
                            "Phase 3 unmanaged ODM baseline restore failed; rolling back under hw_reconcile_lock"
                        );
                        return self.rollback_phase3_error_locked(
                            allow_during_resume,
                            &mut undo,
                            start_epoch,
                            rollback_failed,
                            &guard,
                        );
                    }
                }
            }
            if let Some(outcome) = self.check_phase3_abort_locked(
                allow_during_resume,
                &mut undo,
                start_epoch,
                rollback_failed,
                &guard,
            ) {
                return outcome;
            }
            let tdp_dirty = rewrote_odm_in_phase3
                || self.tdp_write_seq.load(Ordering::SeqCst) != post_phase2_tdp_seq;
            if tdp_dirty && has_tdps {
                for (idx, &target_w) in target_tdps.iter().enumerate() {
                    if let Some(outcome) = self.check_phase3_abort_locked(
                        allow_during_resume,
                        &mut undo,
                        start_epoch,
                        rollback_failed,
                        &guard,
                    ) {
                        return outcome;
                    }
                    if !matches!(self.platform.read_tdp(idx), Ok(actual) if actual == target_w) {
                        if let Some(outcome) = self.check_phase3_abort_locked(
                            allow_during_resume,
                            &mut undo,
                            start_epoch,
                            rollback_failed,
                            &guard,
                        ) {
                            return outcome;
                        }
                        let ok = self.write_tdp_verified(idx, target_w);
                        expected_post_odm_tdp_seq = expected_post_odm_tdp_seq.wrapping_add(2);
                        if !ok {
                            warn!(
                                profile_id = %profile.id,
                                channel = idx,
                                target_w,
                                "Phase 3 TDP re-verification failed; rolling back under hw_reconcile_lock"
                            );
                            return self.rollback_phase3_error_locked(
                                allow_during_resume,
                                &mut undo,
                                start_epoch,
                                rollback_failed,
                                &guard,
                            );
                        }
                    }
                }
            }
            if (tdp_dirty || has_other_in_flight_tx)
                && managed_tdp_len < self.capabilities.tdp_channels
                && target_odm_code.is_none()
            {
                for idx in managed_tdp_len..self.capabilities.tdp_channels {
                    if let Some(base_w) = self.lookup_other_in_flight_tdp(tx_id, idx) {
                        if let Some(outcome) = self.check_phase3_abort_locked(
                            allow_during_resume,
                            &mut undo,
                            start_epoch,
                            rollback_failed,
                            &guard,
                        ) {
                            return outcome;
                        }
                        if !matches!(self.platform.read_tdp(idx), Ok(actual) if actual == base_w) {
                            if let Some(outcome) = self.check_phase3_abort_locked(
                                allow_during_resume,
                                &mut undo,
                                start_epoch,
                                rollback_failed,
                                &guard,
                            ) {
                                return outcome;
                            }
                            if !self.write_tdp_verified(idx, base_w) {
                                warn!(
                                    profile_id = %profile.id,
                                    channel = idx,
                                    base_w,
                                    "Phase 3 unmanaged TDP baseline restore failed; rolling back under hw_reconcile_lock"
                                );
                                return self.rollback_phase3_error_locked(
                                    allow_during_resume,
                                    &mut undo,
                                    start_epoch,
                                    rollback_failed,
                                    &guard,
                                );
                            }
                        }
                    }
                }
            }
            if let Some(outcome) = self.check_phase3_abort_locked(
                allow_during_resume,
                &mut undo,
                start_epoch,
                rollback_failed,
                &guard,
            ) {
                return outcome;
            }
            if self.charging_write_seq.load(Ordering::SeqCst) != post_phase2_charging_seq {
                // Restore unmanaged baselines first so a competing tx's uncommitted complementary
                // threshold cannot reject this profile's managed threshold; if that order fails
                // (e.g., unmanaged start needs managed end raised first), retry after apply.
                let restored_unmanaged_first =
                    self.restore_unmanaged_charging_baselines(committed_profile, tx_id);
                if let Some(outcome) = self.check_phase3_abort_locked(
                    allow_during_resume,
                    &mut undo,
                    start_epoch,
                    rollback_failed,
                    &guard,
                ) {
                    return outcome;
                }
                match self.apply_charging_settings_checked(
                    committed_profile,
                    Some(tx_id),
                    super::charging::ChargingSkipMask::default(),
                ) {
                    Ok(rb) => {
                        if let Some(ref mut existing) = undo.charging_rb {
                            existing.merge_from(rb);
                        } else {
                            undo.charging_rb = Some(rb);
                        }
                        if !restored_unmanaged_first {
                            if let Some(outcome) = self.check_phase3_abort_locked(
                                allow_during_resume,
                                &mut undo,
                                start_epoch,
                                rollback_failed,
                                &guard,
                            ) {
                                return outcome;
                            }
                        }
                        if !restored_unmanaged_first
                            && !self.restore_unmanaged_charging_baselines(committed_profile, tx_id)
                        {
                            warn!(
                                profile_id = %profile.id,
                                "Phase 3 unmanaged charging baseline restore failed; rolling back under hw_reconcile_lock"
                            );
                            return self.rollback_phase3_error_locked(
                                allow_during_resume,
                                &mut undo,
                                start_epoch,
                                rollback_failed,
                                &guard,
                            );
                        }
                    }
                    Err(partial_rb) => {
                        if let Some(ref mut existing) = undo.charging_rb {
                            existing.merge_from(*partial_rb);
                        } else {
                            undo.charging_rb = Some(*partial_rb);
                        }
                        warn!(
                            profile_id = %profile.id,
                            "Phase 3 charging re-verification failed; rolling back under hw_reconcile_lock"
                        );
                        return self.rollback_phase3_error_locked(
                            allow_during_resume,
                            &mut undo,
                            start_epoch,
                            rollback_failed,
                            &guard,
                        );
                    }
                }
            } else if has_other_in_flight_tx
                && !self.restore_unmanaged_charging_baselines(committed_profile, tx_id)
            {
                warn!(
                    profile_id = %profile.id,
                    "Phase 3 unmanaged charging baseline restore failed; rolling back under hw_reconcile_lock"
                );
                return self.rollback_phase3_error_locked(
                    allow_during_resume,
                    &mut undo,
                    start_epoch,
                    rollback_failed,
                    &guard,
                );
            }
            if let Some(outcome) = self.check_phase3_abort_locked(
                allow_during_resume,
                &mut undo,
                start_epoch,
                rollback_failed,
                &guard,
            ) {
                return outcome;
            }
            if self.ctgp_write_seq.load(Ordering::SeqCst) != post_phase2_ctgp_seq
                || (has_other_in_flight_tx && target_ctgp_offset.is_none())
            {
                let ctgp_ok = if let Some(offset) = target_ctgp_offset {
                    if !self.is_vendor_unsupported()
                        && !ucc_config::is_read_only_preview()
                        && self.has_ctgp_controller()
                    {
                        if undo.prev_ctgp.is_none() {
                            undo.prev_ctgp = self.snapshot_unmanaged_ctgp_baseline(tx_id);
                        }
                        if let Some(actual_offset) =
                            self.set_nvidia_power_offset_for_profile_tx(offset)
                        {
                            undo.wrote_ctgp = true;
                            applied_ctgp = Some(actual_offset);
                            true
                        } else {
                            undo.wrote_ctgp = true;
                            false
                        }
                    } else {
                        true
                    }
                } else if !self.is_vendor_unsupported()
                    && !ucc_config::is_read_only_preview()
                    && self.has_ctgp_controller()
                {
                    if let Some(base) = self.lookup_other_in_flight_ctgp(tx_id) {
                        self.restore_ctgp_baseline(Some(base), Some(start_epoch))
                    } else {
                        true
                    }
                } else {
                    true
                };
                if !ctgp_ok {
                    warn!(
                        profile_id = %profile.id,
                        "Phase 3 cTGP re-verification failed; rolling back under hw_reconcile_lock"
                    );
                    return self.rollback_phase3_error_locked(
                        allow_during_resume,
                        &mut undo,
                        start_epoch,
                        rollback_failed,
                        &guard,
                    );
                }
            }
            if let Some(outcome) = self.check_phase3_abort_locked(
                allow_during_resume,
                &mut undo,
                start_epoch,
                rollback_failed,
                &guard,
            ) {
                return outcome;
            }
            if self.kb_write_seq.load(Ordering::SeqCst) != post_phase2_kb_seq
                || (has_other_in_flight_tx && !Self::profile_has_keyboard(committed_profile))
            {
                let kb_ok = if Self::profile_has_keyboard(committed_profile) {
                    let pre_phase3_kb_seq = self.kb_write_seq.load(Ordering::SeqCst);
                    match self.apply_profile_keyboard(committed_profile, None, allow_during_resume)
                    {
                        Ok((applied, snap)) => {
                            if undo.prev_kb.is_none() {
                                undo.prev_kb = snap;
                            }
                            if applied {
                                undo.wrote_kb = true;
                            }
                            post_phase2_kb_seq =
                                pre_phase3_kb_seq.wrapping_add(if applied { 2 } else { 0 });
                            true
                        }
                        Err((wrote_hw, snap)) => {
                            if undo.prev_kb.is_none() {
                                undo.prev_kb = snap;
                            }
                            if wrote_hw {
                                undo.wrote_kb = true;
                            }
                            false
                        }
                    }
                } else if let Some(ref kb) = self.lookup_other_in_flight_kb(tx_id) {
                    self.restore_keyboard_rollback(kb, Some(start_epoch))
                } else {
                    true
                };
                if !kb_ok {
                    warn!(
                        profile_id = %profile.id,
                        "Phase 3 keyboard re-verification failed; rolling back under hw_reconcile_lock"
                    );
                    return self.rollback_phase3_error_locked(
                        allow_during_resume,
                        &mut undo,
                        start_epoch,
                        rollback_failed,
                        &guard,
                    );
                }
            }
            if let Some(outcome) = self.check_phase3_abort_locked(
                allow_during_resume,
                &mut undo,
                start_epoch,
                rollback_failed,
                &guard,
            ) {
                return outcome;
            }
            let cpu_seq_drifted = self.cpu_write_seq.load(Ordering::SeqCst) != post_phase1_cpu_seq;
            let collect_unmanaged_cpu_restores =
                |managed: &std::collections::HashSet<std::path::PathBuf>,
                 already_handled: &std::collections::HashSet<std::path::PathBuf>,
                 include_epp: bool|
                 -> (Vec<(std::path::PathBuf, String)>, Vec<std::path::PathBuf>) {
                    let candidates: Vec<(std::path::PathBuf, String)> = {
                        let inflight = self.lock_mutex(&self.in_flight_cpu_baselines);
                        let mut earliest: std::collections::HashMap<
                            std::path::PathBuf,
                            (u64, String),
                        > = std::collections::HashMap::new();
                        for (id, path, prev) in inflight.iter() {
                            if *id != tx_id
                                && !managed.contains(path)
                                && !already_handled.contains(path)
                            {
                                earliest
                                    .entry(path.clone())
                                    .and_modify(|cur| {
                                        if *id < cur.0 {
                                            *cur = (*id, prev.clone());
                                        }
                                    })
                                    .or_insert_with(|| (*id, prev.clone()));
                            }
                        }
                        earliest
                            .into_iter()
                            .map(|(path, (_, prev))| (path, prev))
                            .collect()
                    };
                    let onlining_dirs: std::collections::HashSet<std::path::PathBuf> = candidates
                        .iter()
                        .filter_map(|(path, prev)| {
                            (path.file_name().and_then(|n| n.to_str()) == Some("online")
                                && prev.trim() == "1")
                                .then(|| path.parent().map(std::path::Path::to_path_buf))
                                .flatten()
                        })
                        .collect();
                    let mut to_restore = Vec::new();
                    let mut skipped_offline = Vec::new();
                    for (path, prev) in candidates {
                        let is_epp = path.file_name().and_then(|n| n.to_str())
                            == Some("energy_performance_preference");
                        if is_epp && !include_epp {
                            continue;
                        }
                        let is_cpufreq = path
                            .parent()
                            .and_then(|p| p.file_name())
                            .and_then(|n| n.to_str())
                            == Some("cpufreq");
                        let cpu_is_offline = is_cpufreq
                            && path
                                .parent()
                                .and_then(|p| p.parent())
                                .is_some_and(|cpu_dir| {
                                    !onlining_dirs.contains(cpu_dir)
                                        && self
                                            .sysfs
                                            .read(&cpu_dir.join("online"))
                                            .is_ok_and(|v| v.trim() == "0")
                                });
                        if cpu_is_offline {
                            skipped_offline.push(path);
                        } else {
                            to_restore.push((path, prev));
                        }
                    }
                    (to_restore, skipped_offline)
                };
            let mut restored_any_governor = false;
            if cpu_seq_drifted || has_other_in_flight_tx {
                // Restore non-EPP unmanaged CPU baselines (e.g. a competing `performance` governor)
                // BEFORE re-applying managed CPU settings so managed EPP writes do not hit EBUSY,
                // while deferring unmanaged EPP until after managed governor is restored.
                let (unmanaged_restores, _) = collect_unmanaged_cpu_restores(
                    &cpu_managed_paths,
                    &restored_unmanaged_cpu_paths,
                    false,
                );
                if !unmanaged_restores.is_empty() {
                    restored_any_governor = unmanaged_restores.iter().any(|(path, _)| {
                        path.file_name().and_then(|n| n.to_str()) == Some("scaling_governor")
                    });
                    for (path, _) in &unmanaged_restores {
                        restored_unmanaged_cpu_paths.insert(path.clone());
                    }
                    if !self.rollback_cpu_writes(unmanaged_restores) {
                        warn!(
                            profile_id = %profile.id,
                            "Phase 3 unmanaged CPU baseline restoration failed; rolling back under hw_reconcile_lock"
                        );
                        return self.rollback_phase3_error_locked(
                            allow_during_resume,
                            &mut undo,
                            start_epoch,
                            rollback_failed,
                            &guard,
                        );
                    }
                }
            }
            if cpu_seq_drifted || restored_any_governor {
                match self.apply_cpu_settings_deferred_rollback(profile, Some(tx_id)) {
                    Ok(res) => {
                        cpu_fully_applied = res.fully_applied;
                        cpu_managed_paths.extend(res.managed_paths);
                        for (path, prev) in res.rollback {
                            if !undo.cpu_rollback.iter().any(|(p, _)| p == &path) {
                                undo.cpu_rollback.push((path, prev));
                            }
                        }
                    }
                    Err((err, partial_rb)) => {
                        for (path, prev) in partial_rb {
                            if !undo.cpu_rollback.iter().any(|(p, _)| p == &path) {
                                undo.cpu_rollback.push((path, prev));
                            }
                        }
                        warn!(
                            profile_id = %profile.id,
                            error = %err,
                            "Phase 3 CPU re-verification failed; rolling back under hw_reconcile_lock"
                        );
                        return self.rollback_phase3_error_locked(
                            allow_during_resume,
                            &mut undo,
                            start_epoch,
                            rollback_failed,
                            &guard,
                        );
                    }
                }
            }
            if cpu_seq_drifted || restored_any_governor || has_other_in_flight_tx {
                // Second pass: restore non-EPP unmanaged baselines on cores newly brought online
                // above; if any `scaling_governor` was restored here, re-apply managed CPU
                // settings so managed EPP is no longer blocked by EBUSY, then restore unmanaged EPP.
                let (unmanaged_non_epp, _) = collect_unmanaged_cpu_restores(
                    &cpu_managed_paths,
                    &restored_unmanaged_cpu_paths,
                    false,
                );
                let mut restored_governor_pass2 = false;
                if !unmanaged_non_epp.is_empty() {
                    restored_governor_pass2 = unmanaged_non_epp.iter().any(|(path, _)| {
                        path.file_name().and_then(|n| n.to_str()) == Some("scaling_governor")
                    });
                    for (path, _) in &unmanaged_non_epp {
                        restored_unmanaged_cpu_paths.insert(path.clone());
                    }
                    if !self.rollback_cpu_writes(unmanaged_non_epp) {
                        warn!(
                            profile_id = %profile.id,
                            "Phase 3 post-apply unmanaged CPU baseline restoration failed; rolling back under hw_reconcile_lock"
                        );
                        return self.rollback_phase3_error_locked(
                            allow_during_resume,
                            &mut undo,
                            start_epoch,
                            rollback_failed,
                            &guard,
                        );
                    }
                }
                if restored_governor_pass2 {
                    match self.apply_cpu_settings_deferred_rollback(profile, Some(tx_id)) {
                        Ok(res) => {
                            cpu_fully_applied = res.fully_applied;
                            cpu_managed_paths.extend(res.managed_paths);
                            for (path, prev) in res.rollback {
                                if !undo.cpu_rollback.iter().any(|(p, _)| p == &path) {
                                    undo.cpu_rollback.push((path, prev));
                                }
                            }
                        }
                        Err((err, partial_rb)) => {
                            for (path, prev) in partial_rb {
                                if !undo.cpu_rollback.iter().any(|(p, _)| p == &path) {
                                    undo.cpu_rollback.push((path, prev));
                                }
                            }
                            warn!(
                                profile_id = %profile.id,
                                error = %err,
                                "Phase 3 post-governor CPU re-verification failed; rolling back under hw_reconcile_lock"
                            );
                            return self.rollback_phase3_error_locked(
                                allow_during_resume,
                                &mut undo,
                                start_epoch,
                                rollback_failed,
                                &guard,
                            );
                        }
                    }
                }
                let (unmanaged_restores, skipped_offline) = collect_unmanaged_cpu_restores(
                    &cpu_managed_paths,
                    &restored_unmanaged_cpu_paths,
                    true,
                );
                for path in skipped_offline {
                    restored_unmanaged_cpu_paths.insert(path);
                }
                if !unmanaged_restores.is_empty() {
                    for (path, _) in &unmanaged_restores {
                        restored_unmanaged_cpu_paths.insert(path.clone());
                    }
                    if !self.rollback_cpu_writes(unmanaged_restores) {
                        warn!(
                            profile_id = %profile.id,
                            "Phase 3 post-apply unmanaged EPP restoration failed; rolling back under hw_reconcile_lock"
                        );
                        return self.rollback_phase3_error_locked(
                            allow_during_resume,
                            &mut undo,
                            start_epoch,
                            rollback_failed,
                            &guard,
                        );
                    }
                }
            }
            if let Some(outcome) = self.check_phase3_abort_locked(
                allow_during_resume,
                &mut undo,
                start_epoch,
                rollback_failed,
                &guard,
            ) {
                return outcome;
            }
            if (self.tcc_write_seq.load(Ordering::SeqCst) != post_phase2_tcc_seq
                || (has_other_in_flight_tx && committed_profile.cpu.max_temp_c.is_none()))
                && self.platform.is_available()
            {
                if let Some(max_temp_c) = committed_profile.cpu.max_temp_c {
                    let offset = 105u8.saturating_sub(max_temp_c);
                    match self.set_tcc_offset_tracked(offset) {
                        Ok(()) => {
                            undo.wrote_tcc = true;
                            applied_tcc = Some(offset);
                        }
                        Err(PlatformError::Unsupported(_)) => {}
                        Err(err) => {
                            undo.wrote_tcc = true;
                            warn!(
                                profile_id = %profile.id,
                                offset,
                                error = %err,
                                "Phase 3 TCC offset re-verification failed; rolling back under hw_reconcile_lock"
                            );
                            return self.rollback_phase3_error_locked(
                                allow_during_resume,
                                &mut undo,
                                start_epoch,
                                rollback_failed,
                                &guard,
                            );
                        }
                    }
                } else if let Some(base_tcc) = self.lookup_other_in_flight_tcc(tx_id) {
                    match self.set_tcc_offset_tracked(base_tcc) {
                        Ok(()) | Err(PlatformError::Unsupported(_)) => {}
                        Err(err) => {
                            warn!(
                                profile_id = %profile.id,
                                base_tcc,
                                error = %err,
                                "Phase 3 unmanaged TCC baseline restore failed; rolling back under hw_reconcile_lock"
                            );
                            return self.rollback_phase3_error_locked(
                                allow_during_resume,
                                &mut undo,
                                start_epoch,
                                rollback_failed,
                                &guard,
                            );
                        }
                    }
                }
            }
            if let Some(outcome) = self.check_phase3_abort_locked(
                allow_during_resume,
                &mut undo,
                start_epoch,
                rollback_failed,
                &guard,
            ) {
                return outcome;
            }
            if (self.brightness_write_seq.load(Ordering::SeqCst) != post_phase2_brightness_seq
                || (has_other_in_flight_tx && !profile.display.use_brightness))
                && self.discover_backlight_device().is_some()
            {
                if profile.display.use_brightness {
                    let (br_ok, br_own_writes) = self
                        .set_display_brightness_internal_counted(profile.display.brightness, false);
                    if !br_ok {
                        if br_own_writes > 0 {
                            undo.wrote_brightness = true;
                        }
                        warn!(
                            profile_id = %profile.id,
                            brightness = profile.display.brightness,
                            "Phase 3 display brightness re-verification failed; rolling back under hw_reconcile_lock"
                        );
                        return self.rollback_phase3_error_locked(
                            allow_during_resume,
                            &mut undo,
                            start_epoch,
                            rollback_failed,
                            &guard,
                        );
                    }
                    undo.wrote_brightness = true;
                    applied_brightness = Some(profile.display.brightness);
                } else if let Some(base_br) = self.lookup_other_in_flight_brightness(tx_id) {
                    if !self.set_display_brightness_internal(base_br) {
                        warn!(
                            profile_id = %profile.id,
                            base_br,
                            "Phase 3 unmanaged display brightness baseline restore failed; rolling back under hw_reconcile_lock"
                        );
                        return self.rollback_phase3_error_locked(
                            allow_during_resume,
                            &mut undo,
                            start_epoch,
                            rollback_failed,
                            &guard,
                        );
                    }
                }
            }
            if let Some(outcome) = self.check_phase3_abort_locked(
                allow_during_resume,
                &mut undo,
                start_epoch,
                rollback_failed,
                &guard,
            ) {
                return outcome;
            }
            if (self.webcam_write_seq.load(Ordering::SeqCst) != post_phase2_webcam_seq
                || (has_other_in_flight_tx && !profile.webcam.use_status))
                && self.webcam_sw_available_impl()
            {
                if profile.webcam.use_status {
                    let (wc_ok, wc_wrote_hw) = self.set_webcam_tracked(profile.webcam.status);
                    if wc_wrote_hw && undo.prev_webcam.is_some() {
                        undo.wrote_webcam = true;
                    }
                    if !wc_ok {
                        warn!(
                            profile_id = %profile.id,
                            status = profile.webcam.status,
                            "Phase 3 webcam re-verification failed; rolling back under hw_reconcile_lock"
                        );
                        return self.rollback_phase3_error_locked(
                            allow_during_resume,
                            &mut undo,
                            start_epoch,
                            rollback_failed,
                            &guard,
                        );
                    }
                    undo.wrote_webcam = true;
                    applied_webcam = Some(profile.webcam.status);
                } else if let Some(base_wc) = self.lookup_other_in_flight_webcam(tx_id) {
                    let (wc_ok, wc_wrote_hw) = self.set_webcam_tracked(base_wc);
                    if wc_wrote_hw && undo.prev_webcam.is_some() {
                        undo.wrote_webcam = true;
                    }
                    if !wc_ok {
                        warn!(
                            profile_id = %profile.id,
                            base_wc,
                            "Phase 3 unmanaged webcam baseline restore failed; rolling back under hw_reconcile_lock"
                        );
                        return self.rollback_phase3_error_locked(
                            allow_during_resume,
                            &mut undo,
                            start_epoch,
                            rollback_failed,
                            &guard,
                        );
                    }
                }
            }
            if let Some(outcome) = self.check_phase3_abort_locked(
                allow_during_resume,
                &mut undo,
                start_epoch,
                rollback_failed,
                &guard,
            ) {
                return outcome;
            }
            if (self.dynamic_boost_write_seq.load(Ordering::SeqCst)
                != post_phase2_dynamic_boost_seq
                || (has_other_in_flight_tx && committed_profile.nvidia_dynamic_boost_w.is_none()))
                && !self.is_vendor_unsupported()
                && !ucc_config::is_read_only_preview()
            {
                if let Some(watts) = committed_profile.nvidia_dynamic_boost_w {
                    match self.apply_platform_dynamic_boost(watts) {
                        Ok(()) => {
                            undo.wrote_dynamic_boost = true;
                            applied_dynamic_boost = Some(watts);
                        }
                        Err(PlatformError::Unsupported(_)) => {}
                        Err(err) => {
                            undo.wrote_dynamic_boost = true;
                            warn!(
                                profile_id = %profile.id,
                                watts,
                                error = %err,
                                "Phase 3 NVIDIA Dynamic Boost re-verification failed; rolling back under hw_reconcile_lock"
                            );
                            return self.rollback_phase3_error_locked(
                                allow_during_resume,
                                &mut undo,
                                start_epoch,
                                rollback_failed,
                                &guard,
                            );
                        }
                    }
                } else if let Some(base_db) = self.lookup_other_in_flight_dynamic_boost(tx_id) {
                    match self.apply_platform_dynamic_boost(base_db) {
                        Ok(()) | Err(PlatformError::Unsupported(_)) => {}
                        Err(err) => {
                            warn!(
                                profile_id = %profile.id,
                                base_db,
                                error = %err,
                                "Phase 3 unmanaged NVIDIA Dynamic Boost baseline restore failed; rolling back under hw_reconcile_lock"
                            );
                            return self.rollback_phase3_error_locked(
                                allow_during_resume,
                                &mut undo,
                                start_epoch,
                                rollback_failed,
                                &guard,
                            );
                        }
                    }
                }
            }

            if let Some(outcome) = self.check_phase3_abort_locked(
                allow_during_resume,
                &mut undo,
                start_epoch,
                rollback_failed,
                &guard,
            ) {
                return outcome;
            }

            let mut pending_settings_save: Option<ucc_config::UccSettings> = None;
            let mut pending_deleted_name: Option<String> = None;
            let cfg_mgr_guard = if persist_state_updates.is_some()
                || persist_profile_update.is_some()
                || expected_stored_profile.is_some()
                || delete_profile_id.is_some()
            {
                let mgr = self.lock_mutex(&self.config_manager);
                let mut stale_err = false;
                let mut candidate = self.read_rw(&self.settings).clone();
                let valid = if persist_state_updates.is_some()
                    || persist_profile_update.is_some()
                    || delete_profile_id.is_some()
                {
                    (|| {
                        if let Some(expected) = expected_stored_profile {
                            match candidate.get_profile_or_builtin(&expected.id) {
                                None => return None,
                                Some(stored) if stored != expected => {
                                    stale_err = true;
                                    return None;
                                }
                                Some(_) => {}
                            }
                        }
                        if let Some((updated_prof, require_existing)) = persist_profile_update {
                            if super::profile_readback::is_builtin_profile_id(&updated_prof.id)
                                || (require_existing
                                    && !candidate.profiles.contains_key(&updated_prof.id))
                            {
                                return None;
                            }
                            if !candidate.profiles.contains_key(&updated_prof.id) {
                                let custom_count = candidate
                                    .profiles
                                    .keys()
                                    .filter(|id| {
                                        !super::profile_readback::is_builtin_profile_id(id)
                                    })
                                    .count();
                                if custom_count >= MAX_CUSTOM_PROFILES {
                                    return None;
                                }
                            }
                            candidate
                                .profiles
                                .insert(updated_prof.id.clone(), updated_prof.clone());
                        }
                        if let Some(del_id) = delete_profile_id {
                            if super::profile_readback::is_builtin_profile_id(del_id)
                                || del_id == committed_profile.id
                            {
                                return None;
                            }
                            let removed = candidate.profiles.remove(del_id)?;
                            pending_deleted_name = Some(removed.name);
                            let fallback_id = default_office_profile().id;
                            for target in candidate.state_map.values_mut() {
                                if target == del_id {
                                    *target = fallback_id.clone();
                                }
                            }
                        }
                        if let Some(updates) = persist_state_updates {
                            if updates.iter().any(|(_, prof_id)| {
                                !prof_id.is_empty()
                                    && candidate.get_profile_or_builtin(prof_id).is_none()
                            }) {
                                return None;
                            }
                            for (state_key, prof_id) in updates {
                                if prof_id.is_empty() {
                                    candidate.state_map.remove(state_key);
                                } else {
                                    candidate
                                        .state_map
                                        .insert(state_key.clone(), prof_id.clone());
                                }
                            }
                        }
                        Some(())
                    })()
                    .is_some()
                } else if let Some(expected) = expected_stored_profile {
                    match candidate.get_profile_or_builtin(&expected.id) {
                        None => false,
                        Some(stored) if stored != expected => {
                            stale_err = true;
                            false
                        }
                        Some(_) => true,
                    }
                } else {
                    true
                };
                if !valid {
                    drop(mgr);
                    if let Some(aborted) = self.check_phase3_abort_locked(
                        allow_during_resume,
                        &mut undo,
                        start_epoch,
                        rollback_failed,
                        &guard,
                    ) {
                        return aborted;
                    }
                    if !self.rollback_tx_locked(&mut undo, Some(start_epoch), &guard) {
                        *rollback_failed = true;
                    }
                    return if stale_err {
                        ApplyOutcome::StaleRevision
                    } else {
                        ApplyOutcome::Failed
                    };
                }
                if (persist_state_updates.is_some()
                    || persist_profile_update.is_some()
                    || delete_profile_id.is_some())
                    && candidate != *self.read_rw(&self.settings)
                {
                    pending_settings_save = Some(candidate);
                }
                Some(mgr)
            } else {
                None
            };

            // C05 (#57 / #76): Re-check latched journal durability fence under `hw_reconcile_lock`
            // so a concurrent in-flight transaction cannot commit after another transaction already
            // latched `journal_recovery_blocked` / `durability_unknown`.
            if self.is_tx_journal_blocked() {
                drop(cfg_mgr_guard);
                return ApplyOutcome::OutcomeUnknown;
            }

            let phase3_lifecycle_ok = if allow_during_resume {
                self.allows_runtime_resume_reconcile()
            } else {
                self.allows_runtime_mutation()
            };
            if self.write_aborted_by_shutdown()
                || self.cooler_suspending.load(Ordering::SeqCst)
                || self.is_ec_poisoned()
                || !phase3_lifecycle_ok
            {
                drop(cfg_mgr_guard);
                if let Some(outcome) = self.check_phase3_abort_locked(
                    allow_during_resume,
                    &mut undo,
                    start_epoch,
                    rollback_failed,
                    &guard,
                ) {
                    return outcome;
                }
                // R3-P2: Transient abort cleared in the TOCTOU window; roll back hardware
                // before returning `Failed` so the journal never records a false `Compensated`.
                if !self.rollback_tx_locked(&mut undo, Some(start_epoch), &guard) {
                    *rollback_failed = true;
                    self.mark_rollback_dirty_if_live_abort_locked();
                }
                return ApplyOutcome::Failed;
            }

            if !is_lease_apply {
                if let Some(del_id) = delete_profile_id {
                    let del_name = self
                        .read_rw(&self.settings)
                        .profiles
                        .get(del_id)
                        .map(|p| p.name.clone());
                    if self
                        .facade
                        .has_active_safety_temp_profile_lease_for(del_id, del_name.as_deref())
                    {
                        warn!(
                            profile_id = %del_id,
                            "Rolling back profile delete tx: Safety TempProfile lease targets profile"
                        );
                        drop(cfg_mgr_guard);
                        if let Some(aborted) = self.check_phase3_abort_locked(
                            allow_during_resume,
                            &mut undo,
                            start_epoch,
                            rollback_failed,
                            &guard,
                        ) {
                            return aborted;
                        }
                        if !self.rollback_tx_locked(&mut undo, Some(start_epoch), &guard) {
                            *rollback_failed = true;
                        }
                        return ApplyOutcome::Failed;
                    }
                }
                if let Some((lease_target, lease_priority)) =
                    self.facade.active_temp_profile_lease_target_with_priority()
                {
                    let is_safety_lease = lease_priority == ucc_contracts::LeasePriority::Safety;
                    let resolved_lease_id = self.resolve_temp_profile_alias(&lease_target);
                    let updating_same_leased_profile = !is_safety_lease
                        && persist_profile_update.is_some()
                        && committed_profile.id == resolved_lease_id;
                    let deleting_leased_profile =
                        !is_safety_lease && delete_profile_id == Some(resolved_lease_id.as_str());
                    if !updating_same_leased_profile && !deleting_leased_profile {
                        warn!(
                            profile_id = %committed_profile.id,
                            active_lease = %lease_target,
                            "Rolling back legacy profile tx: TempProfile lease became active during Phase 2"
                        );
                        drop(cfg_mgr_guard);
                        if let Some(aborted) = self.check_phase3_abort_locked(
                            allow_during_resume,
                            &mut undo,
                            start_epoch,
                            rollback_failed,
                            &guard,
                        ) {
                            return aborted;
                        }
                        if !self.rollback_tx_locked(&mut undo, Some(start_epoch), &guard) {
                            *rollback_failed = true;
                        }
                        return ApplyOutcome::StaleRevision;
                    }
                }
            }

            // C05 (#57 / #76) & R10-W4-1 / R2-W4-3: Route Phase 3 persistence and `StateStore`
            // transaction commit through `UccdFacade::execute_profile_tx` (`ProfileTxEngine`,
            // `software_only: true` so durable intent/terminal records remain single-owned by
            // `DurableProfileJournalGuard` without double-journaling). Gate `settings.json`
            // replacement on a durable unresolved `Dispatched` journal fence, and only record
            // terminal `ConfirmedApplied` AFTER both `renameat` and parent-directory `fsync`
            // succeed.
            let pre_tx_profile_name = self
                .read_rw(&self.settings)
                .profiles
                .values()
                .find(|p| p.id == committed_profile.id)
                .map(|p| p.name.clone());
            let pre_tx_base_sync_seq = self.base_profile_sync_seq.load(Ordering::SeqCst);
            let pre_tx_snap = self.facade.state_store().load();
            let updates_base_profile = self.txn_updates_base_profile(
                temp_profile_op,
                persist_state_updates,
                delete_profile_id,
                target_state_key,
            );
            // W12-01/W13-02: Derive `tx_generation` strictly monotonically from
            // `last_committed_profile_gen` (updated ONLY on commit under `hw_reconcile_lock`),
            // decoupled from `next_profile_tx_id`. That ensures `prev_gen == tx_generation - 1`
            // never exceeds an already-committed predecessor's generation even when post-unlock
            // `StateStore` publication is still in flight.
            let base_gen = pre_tx_snap
                .desired
                .revisions
                .profile_gen
                .max(pre_tx_snap.applied.committed_profile_gen);
            let prev_gen = self
                .last_committed_profile_gen
                .load(Ordering::SeqCst)
                .max(base_gen);
            let Some(tx_generation) = prev_gen.checked_add(1) else {
                if !self.facade.is_profile_journal_blocked() {
                    self.facade.defer_journal_durability_unknown();
                }
                drop(cfg_mgr_guard);
                return ApplyOutcome::OutcomeUnknown;
            };
            let tx_req = ucc_daemon_core::TxRequest {
                target_profile_id: committed_profile.id.clone(),
                generation: tx_generation,
                expected_resource_rev: pre_tx_snap.published_revision,
                now_awake_ns: self.facade.clock().awake_now().as_nanos(),
                read_only_preview: ucc_config::is_read_only_preview(),
                software_only: true,
                steps: Vec::new(),
            };
            // W11-01/W11-02/W12-02/W12-03/W13-01/W13-02: Run a lock-free-to-StateStore preflight
            // fence through `ProfileTxEngine` before persisting settings:
            // - Short-circuit on `is_tx_engine_id_exhausted() || is_profile_journal_blocked()` so
            //   `ProfileTxEngine::execute` can never reach its `next_tx_id == None`
            //   `StateStore::writer_lock` path while `hw_reconcile_lock` + `config_manager` are held.
            // - Short-circuit on `is_p0_latched()` without consuming a `tx_id`.
            // - Pass `generation = prev_gen` so a failed/rolled-back transaction never raises
            //   `latest_profile_gen` above an already-committed predecessor's deferred post-unlock
            //   `execute_profile_tx`.
            if self.facade.is_tx_engine_id_exhausted() || self.facade.is_profile_journal_blocked() {
                if !self.facade.is_profile_journal_blocked() {
                    self.facade.defer_journal_durability_unknown();
                }
                drop(cfg_mgr_guard);
                return ApplyOutcome::OutcomeUnknown;
            }
            if !tx_req.read_only_preview && self.facade.tx_engine().is_p0_latched() {
                if self.is_tx_journal_blocked() {
                    drop(cfg_mgr_guard);
                    return ApplyOutcome::OutcomeUnknown;
                }
                drop(cfg_mgr_guard);
                if let Some(aborted) = self.check_phase3_abort_locked(
                    allow_during_resume,
                    &mut undo,
                    start_epoch,
                    rollback_failed,
                    &guard,
                ) {
                    return aborted;
                }
                if !self.rollback_tx_locked(&mut undo, Some(start_epoch), &guard) {
                    *rollback_failed = true;
                }
                return ApplyOutcome::Failed;
            }
            {
                let preflight_req = ucc_daemon_core::TxRequest {
                    target_profile_id: tx_req.target_profile_id.clone(),
                    generation: prev_gen,
                    expected_resource_rev: tx_req.expected_resource_rev,
                    now_awake_ns: tx_req.now_awake_ns,
                    read_only_preview: tx_req.read_only_preview,
                    software_only: true,
                    steps: Vec::new(),
                };
                let mut preflight_ran = false;
                let preflight_report = self.facade.tx_engine().execute(preflight_req, || {
                    preflight_ran = true;
                    ucc_daemon_core::PersistOutcome::NotApplied {
                        reason: "preflight-fence".to_string(),
                    }
                });
                // W13-01: Reserve `u64::MAX` exclusively for an already-in-flight post-unlock
                // `execute_profile_tx` by latching exhaustion at `>= u64::MAX - 1` while still
                // holding `hw_reconcile_lock`, eliminating the TOCTOU window where a concurrent
                // preflight could observe `next_tx_id == None`.
                if preflight_report.tx_id >= u64::MAX - 1
                    || (preflight_report.tx_id == 0
                        && preflight_report.durability_unknown
                        && preflight_report.detail.contains("tx_id space exhausted"))
                {
                    self.facade.mark_tx_engine_id_exhausted();
                    if !self.facade.is_profile_journal_blocked() {
                        self.facade.defer_journal_durability_unknown();
                    }
                    drop(cfg_mgr_guard);
                    return ApplyOutcome::OutcomeUnknown;
                }
                if !preflight_ran {
                    match preflight_report.outcome {
                        ucc_contracts::TxOutcome::Unknown
                        | ucc_contracts::TxOutcome::PartiallyApplied => {
                            if preflight_report.durability_unknown
                                && !self.facade.is_profile_journal_blocked()
                            {
                                self.facade.defer_journal_durability_unknown();
                            }
                            drop(cfg_mgr_guard);
                            return ApplyOutcome::OutcomeUnknown;
                        }
                        _ => {
                            if self.is_tx_journal_blocked() {
                                drop(cfg_mgr_guard);
                                return ApplyOutcome::OutcomeUnknown;
                            }
                            drop(cfg_mgr_guard);
                            if let Some(aborted) = self.check_phase3_abort_locked(
                                allow_during_resume,
                                &mut undo,
                                start_epoch,
                                rollback_failed,
                                &guard,
                            ) {
                                return aborted;
                            }
                            if !self.rollback_tx_locked(&mut undo, Some(start_epoch), &guard) {
                                *rollback_failed = true;
                            }
                            return if preflight_report.superseded {
                                ApplyOutcome::StaleRevision
                            } else {
                                ApplyOutcome::Failed
                            };
                        }
                    }
                }
            }

            // W11-01/W11-02: Perform disk persistence + durable journal fence under
            // `hw_reconcile_lock` + `config_manager`, and defer all `StateStore::writer_lock`
            // publications (`execute_profile_tx`, `commit_transition`, `mark_journal_durability_unknown`)
            // until AFTER `cfg_mgr_guard` and `guard` are dropped.
            let persist_outcome = if ucc_config::is_read_only_preview() {
                ucc_daemon_core::PersistOutcome::NotApplied {
                    reason: "rejected in ReadOnlyPreview mode".to_string(),
                }
            } else if self.facade.is_profile_journal_blocked() {
                ucc_daemon_core::PersistOutcome::RecoveryRequired {
                    reason: "Profile transaction blocked: journal durability unknown or unresolved recovery pending".to_string(),
                }
            } else if let (Some(candidate), Some(mgr)) =
                (pending_settings_save, cfg_mgr_guard.as_ref())
            {
                let mut gate_committed = false;
                let save_res = mgr.save_with_gate(&candidate, || {
                    let ok = match journal_tx_guard.as_mut() {
                        Some(jg) => jg.record_in_flight(),
                        None => true,
                    };
                    if ok {
                        gate_committed = true;
                    } else {
                        let _ = journal_tx_guard.take();
                    }
                    ok
                });
                let save_res = match save_res {
                    Ok(Some(saved_path))
                        if INJECT_NEXT_SETTINGS_DURABILITY_UNCERTAIN
                            .with(|flag| flag.replace(false)) =>
                    {
                        Err(ucc_config::ConfigError::DurabilityUncertain {
                            path: saved_path,
                            source: std::io::Error::other(
                                "injected post-rename parent-dir fsync DurabilityUncertain",
                            ),
                        })
                    }
                    other => other,
                };
                match save_res {
                    Ok(Some(_)) => {
                        self.has_persisted_config.store(true, Ordering::Release);
                        // UCC-05: Record only the `profile:settings` stage here; defer
                        // terminal `ConfirmedApplied` for the transaction until
                        // `apply_fan_and_device_state_locked` (and any in-tx TDP restore)
                        // completes.
                        if let Some(jg) = journal_tx_guard.as_mut() {
                            if !jg.record_stage_applied(JOURNAL_RES_SETTINGS) {
                                ucc_daemon_core::PersistOutcome::RecoveryRequired {
                                    reason: "TxJournal profile:settings stage write failed"
                                        .to_string(),
                                }
                            } else {
                                *self.write_rw(&self.settings) = candidate;
                                ucc_daemon_core::PersistOutcome::Durable
                            }
                        } else {
                            *self.write_rw(&self.settings) = candidate;
                            ucc_daemon_core::PersistOutcome::Durable
                        }
                    }
                    Ok(None) => {
                        let _ = journal_tx_guard.take();
                        ucc_daemon_core::PersistOutcome::RecoveryRequired {
                            reason: "TxJournal Dispatched commit fence failed".to_string(),
                        }
                    }
                    Err(err) if err.is_durability_uncertain() => {
                        // UCC-23: Atomic replace succeeded, but parent-directory durability
                        // could not be proven. Never publish ConfirmedApplied or Durable,
                        // and do not roll back already-applied hardware.
                        warn!(
                            profile_id = %committed_profile.id,
                            error = %err,
                            "Phase 3 settings atomic replace durability uncertain; recording OutcomeUnknown"
                        );
                        if let Some(jg) = journal_tx_guard.as_mut() {
                            let _ = jg.finish(ucc_contracts::WriteState::OutcomeUnknown);
                        }
                        self.facade.defer_journal_durability_unknown();
                        ucc_daemon_core::PersistOutcome::AppliedButDurabilityUnknown {
                            reason: err.to_string(),
                        }
                    }
                    Err(err) if !gate_committed => {
                        warn!(
                            profile_id = %committed_profile.id,
                            error = %err,
                            "Phase 3 settings persistence failed before journal commit; rolling back"
                        );
                        ucc_daemon_core::PersistOutcome::NotApplied {
                            reason: err.to_string(),
                        }
                    }
                    Err(err) => {
                        warn!(
                            profile_id = %committed_profile.id,
                            error = %err,
                            "Phase 3 settings rename/sync failed after durable journal fence; recording OutcomeUnknown"
                        );
                        if let Some(jg) = journal_tx_guard.as_mut() {
                            let _ = jg.finish(ucc_contracts::WriteState::OutcomeUnknown);
                        }
                        self.facade.defer_journal_durability_unknown();
                        ucc_daemon_core::PersistOutcome::RecoveryRequired {
                            reason: err.to_string(),
                        }
                    }
                }
            } else if let Some(jg) = journal_tx_guard.as_mut() {
                // UCC-05: Persist the durable `Dispatched` fence here without writing
                // terminal `ConfirmedApplied` before `apply_fan_and_device_state_locked`.
                if !jg.record_in_flight() {
                    let _ = journal_tx_guard.take();
                    ucc_daemon_core::PersistOutcome::RecoveryRequired {
                        reason: "TxJournal Dispatched commit fence failed".to_string(),
                    }
                } else {
                    ucc_daemon_core::PersistOutcome::Durable
                }
            } else {
                ucc_daemon_core::PersistOutcome::Durable
            };
            match persist_outcome {
                ucc_daemon_core::PersistOutcome::Durable => {}
                ucc_daemon_core::PersistOutcome::NotApplied { .. }
                | ucc_daemon_core::PersistOutcome::StaleRevision { .. } => {
                    let is_stale = matches!(
                        persist_outcome,
                        ucc_daemon_core::PersistOutcome::StaleRevision { .. }
                    );
                    if self.is_tx_journal_blocked() {
                        drop(cfg_mgr_guard);
                        return ApplyOutcome::OutcomeUnknown;
                    }
                    drop(cfg_mgr_guard);
                    if let Some(aborted) = self.check_phase3_abort_locked(
                        allow_during_resume,
                        &mut undo,
                        start_epoch,
                        rollback_failed,
                        &guard,
                    ) {
                        return aborted;
                    }
                    if !self.rollback_tx_locked(&mut undo, Some(start_epoch), &guard) {
                        *rollback_failed = true;
                    }
                    return if is_stale {
                        ApplyOutcome::StaleRevision
                    } else {
                        ApplyOutcome::Failed
                    };
                }
                ucc_daemon_core::PersistOutcome::AppliedButDurabilityUnknown { .. }
                | ucc_daemon_core::PersistOutcome::RecoveryRequired { .. } => {
                    self.facade.defer_journal_durability_unknown();
                    drop(cfg_mgr_guard);
                    return ApplyOutcome::OutcomeUnknown;
                }
            }
            drop(cfg_mgr_guard);
            let mut deferred_by_active_lease = false;
            let mut deleting_leased_profile = false;
            let resolve_lease_target_post_tx = |lease_target: &str| -> String {
                if delete_profile_id == Some(lease_target) || lease_target == committed_profile.id {
                    return lease_target.to_string();
                }
                if self
                    .read_rw(&self.settings)
                    .profiles
                    .values()
                    .any(|p| p.id == lease_target)
                {
                    return lease_target.to_string();
                }
                if let (Some(del_id), Some(del_name)) =
                    (delete_profile_id, pending_deleted_name.as_deref())
                {
                    if del_name.eq_ignore_ascii_case(lease_target) {
                        return del_id.to_string();
                    }
                }
                if let Some(old_name) = pre_tx_profile_name.as_deref() {
                    if old_name.eq_ignore_ascii_case(lease_target) {
                        return committed_profile.id.clone();
                    }
                }
                self.resolve_temp_profile_alias(lease_target)
            };
            if !is_lease_apply {
                if let Some((lease_target, lease_priority)) =
                    self.facade.active_temp_profile_lease_target_with_priority()
                {
                    let is_safety_lease = lease_priority == ucc_contracts::LeasePriority::Safety;
                    let resolved_lease_id = resolve_lease_target_post_tx(&lease_target);
                    let updating_same_leased_profile = !is_safety_lease
                        && persist_profile_update.is_some()
                        && committed_profile.id == resolved_lease_id;
                    deleting_leased_profile =
                        !is_safety_lease && delete_profile_id == Some(resolved_lease_id.as_str());
                    if !updating_same_leased_profile && !deleting_leased_profile {
                        deferred_by_active_lease = true;
                    }
                }
            }
            if let Some(slot) = deleted_profile_name_out {
                *slot = pending_deleted_name;
            }
            if deferred_by_active_lease {
                let rollback_ok = if self.write_aborted_by_shutdown() {
                    let _ = self.abort_apply_on_shutdown_locked(
                        &mut undo,
                        start_epoch,
                        rollback_failed,
                        &guard,
                    );
                    !*rollback_failed && !self.shutdown_wait_expired.load(Ordering::SeqCst)
                } else if self.cooler_suspending.load(Ordering::SeqCst)
                    || self.is_ec_poisoned()
                    || !txn_lifecycle_ok()
                {
                    *rollback_failed = true;
                    self.mark_rollback_dirty_if_live_abort_locked();
                    false
                } else {
                    let ok = self.rollback_tx_locked(&mut undo, Some(start_epoch), &guard);
                    if !ok {
                        *rollback_failed = true;
                    }
                    ok
                };
                *self.lock_mutex(&self.last_applied_profile_state) = None;
                self.notify_power_event();
                if !rollback_ok {
                    if let Some(jg) = journal_tx_guard.as_mut() {
                        let settings_state = if jg.is_stage_applied(JOURNAL_RES_SETTINGS) {
                            ucc_contracts::WriteState::ConfirmedApplied
                        } else {
                            ucc_contracts::WriteState::OutcomeUnknown
                        };
                        let _ = jg.finish_with_states(
                            ucc_contracts::WriteState::CompensationFailed,
                            settings_state,
                            ucc_contracts::WriteState::CompensationFailed,
                        );
                    }
                    self.facade.defer_journal_durability_unknown();
                    return ApplyOutcome::OutcomeUnknown;
                }
                if persist_state_updates.is_some()
                    || persist_profile_update.is_some()
                    || delete_profile_id.is_some()
                {
                    if let Some(jg) = journal_tx_guard.as_mut() {
                        let settings_applied = jg.is_stage_applied(JOURNAL_RES_SETTINGS);
                        if settings_applied {
                            let Some(settings_tx_id) = self.allocate_journal_tx_id() else {
                                self.facade.defer_journal_durability_unknown();
                                return ApplyOutcome::OutcomeUnknown;
                            };
                            if !jg.finish_deferred_settings_applied(
                                settings_tx_id,
                                &committed_profile.id,
                            ) {
                                return ApplyOutcome::OutcomeUnknown;
                            }
                        } else if !jg.finish_with_states(
                            ucc_contracts::WriteState::Compensated,
                            ucc_contracts::WriteState::Compensated,
                            ucc_contracts::WriteState::Compensated,
                        ) {
                            return ApplyOutcome::OutcomeUnknown;
                        }
                    }
                    let deferred_base_sync = updates_base_profile.then(|| {
                        let sync_seq = self
                            .base_profile_sync_seq
                            .fetch_add(1, Ordering::SeqCst)
                            .wrapping_add(1);
                        (
                            self.base_profile_id_for_current_power_state(),
                            self.profile_commit_epoch.load(Ordering::SeqCst),
                            sync_seq,
                        )
                    });
                    drop(guard);
                    if let Some((next_base, commit_epoch, sync_seq)) = deferred_base_sync {
                        if !self.is_tx_journal_blocked() {
                            let _ = self.facade.state_store().try_commit_transition_result(
                                None,
                                |st| {
                                    if self.profile_commit_epoch.load(Ordering::SeqCst)
                                        != commit_epoch
                                        || self.base_profile_sync_seq.load(Ordering::SeqCst)
                                            != sync_seq
                                    {
                                        return Err(());
                                    }
                                    let mut changed = false;
                                    if st.desired.base_profile_id != next_base {
                                        st.desired.base_profile_id = next_base.clone();
                                        changed = true;
                                    }
                                    if let Some(live_lease) =
                                        self.facade.active_temp_profile_lease_target()
                                    {
                                        if st.desired.active_profile_id != live_lease {
                                            st.desired.active_profile_id = live_lease;
                                            changed = true;
                                        }
                                    }
                                    if changed {
                                        Ok(())
                                    } else {
                                        Err(())
                                    }
                                },
                            );
                        }
                    }
                    return ApplyOutcome::Committed;
                }
                return ApplyOutcome::Failed;
            }

            let prev_active_for_delete = delete_profile_id.and_then(|del_id| {
                let cur = self.read_rw(&self.active_profile);
                (cur.id == del_id && !cur.odm_power_limits.is_empty()).then(|| cur.clone())
            });
            {
                let mut active_guard = self.write_rw(&self.active_profile);
                *active_guard = committed_profile.clone();
                self.active_profile_replace_seq
                    .fetch_add(1, Ordering::SeqCst);
            }
            let fan_device_ok = if txn_lifecycle_ok() {
                self.apply_fan_and_device_state_locked(committed_profile, false)
            } else {
                false
            };

            // UCC-05: Restore default TDPs inside the same transaction boundary (before terminal
            // journal commit and commit publication) when deleting an active profile with custom
            // TDP limits in favor of a fallback profile without explicit TDP limits, and retain
            // any unfinished channels across `mode_reapply_pending` retries until restored or
            // overwritten by a profile with explicit TDP limits.
            let mut tdp_restore_ok = true;
            let mut restored_tdp_channels = vec![false; self.capabilities.tdp_channels];
            let mut pending_tdp_channels: Vec<Option<u32>> = {
                let mut pending = self.lock_mutex(&self.pending_delete_tdp_restore);
                let mut merged = pending.take().unwrap_or_default();
                if let Some(prev_active) = prev_active_for_delete {
                    let channels = prev_active
                        .odm_power_limits
                        .len()
                        .min(self.capabilities.tdp_channels);
                    if merged.len() < channels {
                        merged.resize(channels, None);
                    }
                    for (idx, &limit_w) in prev_active
                        .odm_power_limits
                        .iter()
                        .take(channels)
                        .enumerate()
                    {
                        merged[idx] = Some(limit_w);
                    }
                }
                if !committed_profile.odm_power_limits.is_empty() {
                    for slot in merged
                        .iter_mut()
                        .take(committed_profile.odm_power_limits.len())
                    {
                        *slot = None;
                    }
                }
                merged
            };
            if pending_tdp_channels.iter().any(Option::is_some) {
                if !self.platform.is_available() {
                    pending_tdp_channels.clear();
                } else if self.write_aborted_by_shutdown()
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || self.is_ec_poisoned()
                    || !txn_lifecycle_ok()
                {
                    tdp_restore_ok = false;
                } else {
                    let init_tdps = self.lock_mutex(&self.initial_tdp_defaults).clone();
                    let channels = pending_tdp_channels
                        .len()
                        .min(self.capabilities.tdp_channels);
                    for (idx, pending_limit) in
                        pending_tdp_channels.iter_mut().take(channels).enumerate()
                    {
                        let Some(old_limit) = *pending_limit else {
                            continue;
                        };
                        if self.write_aborted_by_shutdown()
                            || self.cooler_suspending.load(Ordering::SeqCst)
                            || self.is_ec_poisoned()
                            || !txn_lifecycle_ok()
                        {
                            tdp_restore_ok = false;
                            break;
                        }
                        // If fallback applied an ODM profile and the EC already reset
                        // this channel away from the deleted profile's custom wattage,
                        // preserve the ODM firmware default instead of clobbering it.
                        if committed_profile.odm_profile_name.is_some() {
                            let prev_w = i32::try_from(old_limit).ok();
                            if matches!(
                                (self.platform.read_tdp(idx).ok(), prev_w),
                                (Some(actual), Some(old_w)) if actual != old_w
                            ) {
                                *pending_limit = None;
                                continue;
                            }
                        }
                        let fallback_w = init_tdps
                            .as_ref()
                            .and_then(|v| v.get(idx).copied().flatten())
                            .or_else(|| {
                                self.platform.read_tdp_limits(idx).ok().map(|(_, max)| max)
                            });
                        if self.txn_aborted_for_live_hw(txn_lifecycle_ok()) {
                            tdp_restore_ok = false;
                            break;
                        }
                        if let Some(default_w) = fallback_w {
                            let wrote = self.write_tdp_verified(idx, default_w);
                            expected_post_odm_tdp_seq = expected_post_odm_tdp_seq.wrapping_add(2);
                            if wrote {
                                *pending_limit = None;
                                if let Some(slot) = restored_tdp_channels.get_mut(idx) {
                                    *slot = true;
                                }
                            } else {
                                warn!(
                                    channel = idx,
                                    default_w,
                                    "apply_profile_txn_inner: failed restoring default TDP during active profile delete"
                                );
                                tdp_restore_ok = false;
                            }
                        } else {
                            warn!(
                                channel = idx,
                                "apply_profile_txn_inner: unable to determine default TDP fallback during active profile delete"
                            );
                            tdp_restore_ok = false;
                        }
                    }
                }
                if pending_tdp_channels.iter().any(Option::is_some) {
                    *self.lock_mutex(&self.pending_delete_tdp_restore) = Some(pending_tdp_channels);
                }
            }

            let device_ok = fan_device_ok && tdp_restore_ok;
            let fan_device_clean = device_ok
                && !self.cooler_suspending.load(Ordering::SeqCst)
                && !self.is_ec_poisoned()
                && !self.is_tx_journal_blocked()
                && txn_lifecycle_ok();

            // UCC-05 / Issue #73: Persist terminal TxJournal state strictly AFTER
            // `apply_fan_and_device_state_locked` (and any in-tx TDP restore) and BEFORE
            // publishing the committed profile. When `!fan_device_clean` (e.g. transient
            // `set_fans_auto` or TDP-restore fault), record `OutcomeUnknown` for
            // `profile:active` and `profile:fan_device` without latching `durability_unknown`:
            // live state transitions to recoverable `PartialDegraded` (`mode_reapply_pending = true`,
            // returning `Committed` -> `ActionOutcome::PartiallyApplied` on typed actions) so the
            // next clean reconcile/apply writes `ConfirmedApplied` across all 3 resources, which
            // `TxJournal::classify_unresolved` automatically uses to cover and clear this entry
            // while still failing closed on crash/restart if the hardware handoff remained unrecovered.
            if let Some(jg) = journal_tx_guard.as_mut() {
                let journal_ok = if fan_device_clean {
                    jg.finish_with_states(
                        ucc_contracts::WriteState::ConfirmedApplied,
                        ucc_contracts::WriteState::ConfirmedApplied,
                        ucc_contracts::WriteState::ConfirmedApplied,
                    )
                } else {
                    let settings_state = if jg.is_stage_applied(JOURNAL_RES_SETTINGS) {
                        ucc_contracts::WriteState::ConfirmedApplied
                    } else {
                        ucc_contracts::WriteState::OutcomeUnknown
                    };
                    jg.finish_with_states(
                        ucc_contracts::WriteState::OutcomeUnknown,
                        settings_state,
                        ucc_contracts::WriteState::OutcomeUnknown,
                    )
                };
                if !journal_ok {
                    drop(_tx_guard);
                    return ApplyOutcome::OutcomeUnknown;
                }
            }

            // Atomically update `temp_profile_name` under `hw_reconcile_lock`.
            match &temp_profile_op {
                TempProfileOp::Keep => {}
                TempProfileOp::Clear => {
                    *self.write_rw(&self.temp_profile_name) = None;
                }
                TempProfileOp::Set { id, from_lease } => {
                    *self.write_rw(&self.temp_profile_name) = Some((id.clone(), *from_lease));
                }
            }

            let allow_baseline_hw_reads = !self.cooler_suspending.load(Ordering::SeqCst)
                && !self.is_ec_poisoned()
                && !self.write_aborted_by_shutdown();
            let hw_tdps = (0..self.capabilities.tdp_channels)
                .map(|idx| {
                    if restored_tdp_channels.get(idx).copied().unwrap_or(false) {
                        let mut inflight = self.lock_mutex(&self.in_flight_tdp_baselines);
                        inflight.retain(|(id, ch, _)| *id == tx_id || *ch != idx);
                        drop(inflight);
                        if allow_baseline_hw_reads {
                            self.platform.read_tdp(idx).ok()
                        } else {
                            None
                        }
                    } else if idx < target_tdps.len() {
                        let mut inflight = self.lock_mutex(&self.in_flight_tdp_baselines);
                        inflight.retain(|(id, ch, _)| *id == tx_id || *ch != idx);
                        drop(inflight);
                        Some(target_tdps[idx])
                    } else if target_odm_code.is_some() {
                        let mut inflight = self.lock_mutex(&self.in_flight_tdp_baselines);
                        inflight.retain(|(id, ch, _)| *id == tx_id || *ch != idx);
                        drop(inflight);
                        if allow_baseline_hw_reads
                            && self.tdp_write_seq.load(Ordering::SeqCst)
                                == expected_post_odm_tdp_seq
                        {
                            let val = self.platform.read_tdp(idx).ok();
                            if self.tdp_write_seq.load(Ordering::SeqCst)
                                == expected_post_odm_tdp_seq
                            {
                                val
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else if allow_baseline_hw_reads {
                        self.snapshot_unmanaged_tdp_baseline(tx_id, idx)
                    } else {
                        None
                    }
                })
                .collect();
            let hw_odm = if let Some(code) = target_odm_code {
                let mut inflight = self.lock_mutex(&self.in_flight_odm_baselines);
                inflight.retain(|(id, _)| *id == tx_id);
                drop(inflight);
                Some(code)
            } else if allow_baseline_hw_reads {
                self.snapshot_unmanaged_odm_baseline(tx_id)
            } else {
                None
            };
            let hw_ctgp = if target_ctgp_offset.is_some() {
                let mut inflight = self.lock_mutex(&self.in_flight_ctgp_baselines);
                inflight.retain(|(id, _)| *id == tx_id);
                drop(inflight);
                applied_ctgp
            } else if allow_baseline_hw_reads {
                self.snapshot_unmanaged_ctgp_baseline(tx_id)
            } else {
                None
            };
            let hw_kb = if Self::profile_has_keyboard(committed_profile) {
                let mut inflight = self.lock_mutex(&self.in_flight_kb_baselines);
                inflight.retain(|(id, _)| *id == tx_id);
                drop(inflight);
                if allow_baseline_hw_reads
                    && self.kb_write_seq.load(Ordering::SeqCst) == post_phase2_kb_seq
                {
                    let snap = self.snapshot_keyboard_rollback();
                    if self.kb_write_seq.load(Ordering::SeqCst) == post_phase2_kb_seq {
                        snap
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else if allow_baseline_hw_reads {
                self.snapshot_unmanaged_kb_baseline(tx_id)
            } else {
                None
            };
            let hw_tcc = if committed_profile.cpu.max_temp_c.is_some() {
                let mut inflight = self.lock_mutex(&self.in_flight_tcc_baselines);
                inflight.retain(|(id, _)| *id == tx_id);
                drop(inflight);
                applied_tcc
            } else if allow_baseline_hw_reads {
                self.snapshot_unmanaged_tcc_baseline(tx_id)
            } else {
                None
            };
            let hw_brightness = if committed_profile.display.use_brightness {
                let mut inflight = self.lock_mutex(&self.in_flight_brightness_baselines);
                inflight.retain(|(id, _)| *id == tx_id);
                drop(inflight);
                applied_brightness
            } else if allow_baseline_hw_reads {
                self.snapshot_unmanaged_brightness_baseline(tx_id)
            } else {
                None
            };
            let hw_webcam = if committed_profile.webcam.use_status {
                let mut inflight = self.lock_mutex(&self.in_flight_webcam_baselines);
                inflight.retain(|(id, _)| *id == tx_id);
                drop(inflight);
                applied_webcam
            } else if allow_baseline_hw_reads {
                self.snapshot_unmanaged_webcam_baseline(tx_id)
            } else {
                None
            };
            let hw_dynamic_boost = if committed_profile.nvidia_dynamic_boost_w.is_some() {
                let mut inflight = self.lock_mutex(&self.in_flight_dynamic_boost_baselines);
                inflight.retain(|(id, _)| *id == tx_id);
                drop(inflight);
                applied_dynamic_boost
            } else if allow_baseline_hw_reads {
                self.snapshot_unmanaged_dynamic_boost_baseline(tx_id)
            } else {
                None
            };
            self.prune_managed_in_flight_charging_baselines(committed_profile, tx_id);
            {
                let mut inflight = self.lock_mutex(&self.in_flight_cpu_baselines);
                inflight.retain(|(id, path, _)| {
                    *id != tx_id
                        && !cpu_managed_paths.contains(path)
                        && !restored_unmanaged_cpu_paths.contains(path)
                });
            }
            // Drop this transaction's in-flight baseline entries BEFORE bumping
            // `profile_commit_epoch` so a subsequent transaction starting at `new_epoch`
            // never inherits this transaction's pre-commit baselines.
            drop(_tx_guard);
            let new_epoch = self
                .profile_commit_epoch
                .fetch_add(1, Ordering::SeqCst)
                .saturating_add(1);
            *self.lock_mutex(&self.latest_committed_profile) = Some(CommittedProfileRecord {
                profile: committed_profile.clone(),
                hw_tdps,
                hw_odm,
                hw_ctgp,
                hw_kb,
                hw_tcc,
                hw_brightness,
                hw_webcam,
                hw_dynamic_boost,
                charging_op_seqs: undo
                    .charging_rb
                    .as_ref()
                    .map(super::charging::ChargingRollback::committed_op_seqs)
                    .unwrap_or_default(),
            });
            if undo.wrote_odm || rewrote_odm_in_phase3 {
                self.invalidate_nvml_power_caches();
            }
            self.record_committed_charging_for_profile(
                committed_profile,
                undo.charging_rb.as_ref(),
            );
            *self.lock_mutex(&self.cpu_policy_applied_rev) = if cpu_fully_applied {
                Some(phase1_effective)
            } else {
                None
            };
            let fan_device_state_clean = fan_device_clean
                && !self.cooler_suspending.load(Ordering::SeqCst)
                && !self.is_ec_poisoned()
                && !self.is_tx_journal_blocked()
                && txn_lifecycle_ok();
            if !fan_device_state_clean {
                *self.lock_mutex(&self.last_applied_profile_state) = None;
            } else if persist_state_updates.is_some()
                || (target_state_key.is_some() && matches!(temp_profile_op, TempProfileOp::Clear))
            {
                if self.expire_due_power_requests() {
                    self.notify_power_event();
                }
                let decision = self.current_decision_state_for(self.detect_physical_power_source());
                if let Some(applied_state) = target_state_key {
                    if decision.profile_state.as_str() == applied_state {
                        *self.lock_mutex(&self.last_applied_profile_state) =
                            Some(applied_state.to_string());
                    } else {
                        *self.lock_mutex(&self.last_applied_profile_state) = None;
                    }
                } else {
                    *self.lock_mutex(&self.last_applied_profile_state) =
                        Some(decision.profile_state.as_str().to_string());
                }
            }
            if fan_device_state_clean {
                self.set_mode_reapply_pending(false);
            } else {
                let was_pending = self.mode_reapply_pending.load(Ordering::SeqCst);
                self.set_mode_reapply_pending(true);
                if !was_pending {
                    self.notify_power_event();
                }
            }
            // W12-01/W12-03: Advance `ProfileTxEngine::latest_profile_gen` ONLY on commit
            // (before releasing `hw_reconcile_lock`) so any stale predecessor preempted before
            // its post-unlock `execute_profile_tx` is deterministically rejected as superseded,
            // while failed/rolled-back transactions never raise `latest_profile_gen`.
            let committed_base_sync_seq = updates_base_profile.then(|| {
                self.base_profile_sync_seq
                    .fetch_add(1, Ordering::SeqCst)
                    .wrapping_add(1)
            });
            self.last_committed_profile_gen
                .fetch_max(tx_generation, Ordering::SeqCst);
            self.facade.tx_engine().advance_profile_gen(tx_generation);
            drop(guard);

            // W11-02 / W22-01: Publish transaction state to `StateStore` ONLY after releasing
            // `hw_reconcile_lock` (and `config_manager`), guarded by `new_epoch` and
            // `base_profile_sync_seq`.
            let mut tx_committed_active_rev: Option<u64> = None;
            let mut post_unlock_tx_unknown = false;
            let mut tx_durability_unknown = false;
            if self.profile_commit_epoch.load(Ordering::SeqCst) == new_epoch {
                let pre_exec_base_sync_seq = self.base_profile_sync_seq.load(Ordering::SeqCst);
                let pre_exec_base_id = if pre_exec_base_sync_seq != pre_tx_base_sync_seq {
                    self.base_profile_id_for_current_power_state()
                } else {
                    pre_tx_snap.desired.base_profile_id.clone()
                };
                let tx_report = self
                    .facade
                    .execute_profile_tx(tx_req, || ucc_daemon_core::PersistOutcome::Durable);
                if tx_report.durability_unknown {
                    tx_durability_unknown = true;
                }
                if tx_report.durability_unknown
                    || tx_report.outcome == ucc_contracts::TxOutcome::Unknown
                    || self.is_tx_journal_blocked()
                {
                    post_unlock_tx_unknown = true;
                }
                if !post_unlock_tx_unknown
                    && tx_report.outcome == ucc_contracts::TxOutcome::Committed
                {
                    // P1-18: `ProfileTxEngine` intentionally keeps `applied.committed_profile_*`
                    // untouched for `software_only: true` requests. Since `uccd` already executed
                    // hardware phases (`*hw_dispatched`) before calling `execute_profile_tx` in
                    // `software_only` mode (to avoid double-journaling), record the committed
                    // profile id/gen here once the commit succeeds.
                    if *hw_dispatched {
                        let _ =
                            self.facade
                                .state_store()
                                .try_commit_transition_result(None, |st| {
                                    if self.profile_commit_epoch.load(Ordering::SeqCst) != new_epoch
                                    {
                                        return Err(());
                                    }
                                    let mut changed = false;
                                    if tx_generation >= st.applied.committed_profile_gen {
                                        if st.applied.committed_profile_id.as_deref()
                                            != Some(committed_profile.id.as_str())
                                        {
                                            st.applied.committed_profile_id =
                                                Some(committed_profile.id.clone());
                                            changed = true;
                                        }
                                        if st.applied.committed_profile_gen < tx_generation {
                                            st.applied.committed_profile_gen = tx_generation;
                                            changed = true;
                                        }
                                    }
                                    if changed {
                                        Ok(())
                                    } else {
                                        Err(())
                                    }
                                });
                    }
                    if !updates_base_profile {
                        let revert_active_to_pre_tx = is_lease_apply;
                        let _ =
                            self.facade
                                .state_store()
                                .try_commit_transition_result(None, |st| {
                                    if self.profile_commit_epoch.load(Ordering::SeqCst) != new_epoch
                                    {
                                        return Err(());
                                    }
                                    let live_lease_target = if deleting_leased_profile {
                                        None
                                    } else {
                                        self.facade.active_temp_profile_lease_target()
                                    };
                                    let mut changed = false;
                                    if st.desired.revisions.profile_gen >= tx_generation {
                                        if self.base_profile_sync_seq.load(Ordering::SeqCst)
                                            == pre_exec_base_sync_seq
                                            && st.desired.base_profile_id == committed_profile.id
                                            && st.desired.base_profile_id != pre_exec_base_id
                                        {
                                            st.desired.base_profile_id = pre_exec_base_id.clone();
                                            changed = true;
                                        }
                                        if !deleting_leased_profile
                                            && st.desired.active_profile_id == committed_profile.id
                                        {
                                            let next_active = if revert_active_to_pre_tx {
                                                Some(live_lease_target.unwrap_or_else(|| {
                                                    pre_tx_snap.desired.active_profile_id.clone()
                                                }))
                                            } else {
                                                live_lease_target
                                            };
                                            if let Some(next_active) = next_active {
                                                if st.desired.active_profile_id != next_active {
                                                    st.desired.active_profile_id = next_active;
                                                    changed = true;
                                                }
                                            }
                                        }
                                    }
                                    if changed {
                                        Ok(())
                                    } else {
                                        Err(())
                                    }
                                });
                        // W22-01: If a concurrent deferred base update or non-active delete bumped
                        // `base_profile_sync_seq` while `execute_profile_tx` was in flight, re-read
                        // the authoritative persisted base profile and restore it in `StateStore`.
                        let seq_after = self.base_profile_sync_seq.load(Ordering::SeqCst);
                        if seq_after != pre_exec_base_sync_seq
                            && self.profile_commit_epoch.load(Ordering::SeqCst) == new_epoch
                            && !self.is_tx_journal_blocked()
                        {
                            let live_base = self.base_profile_id_for_current_power_state();
                            let _ = self.facade.state_store().try_commit_transition_result(
                                None,
                                |st| {
                                    if self.profile_commit_epoch.load(Ordering::SeqCst) != new_epoch
                                        || self.base_profile_sync_seq.load(Ordering::SeqCst)
                                            != seq_after
                                    {
                                        return Err(());
                                    }
                                    if st.desired.base_profile_id != live_base {
                                        st.desired.base_profile_id = live_base.clone();
                                        Ok(())
                                    } else {
                                        Err(())
                                    }
                                },
                            );
                        }
                        if !revert_active_to_pre_tx {
                            let post_tx_snap = self.facade.state_store().load();
                            if post_tx_snap.desired.active_profile_id == committed_profile.id
                                && pre_tx_snap.desired.active_profile_id != committed_profile.id
                            {
                                tx_committed_active_rev = Some(post_tx_snap.published_revision);
                            }
                        }
                    } else if let Some(lease_target) =
                        self.facade.active_temp_profile_lease_target()
                    {
                        if deleting_leased_profile {
                            let post_tx_snap = self.facade.state_store().load();
                            if post_tx_snap.desired.active_profile_id == committed_profile.id
                                && pre_tx_snap.desired.active_profile_id != committed_profile.id
                            {
                                tx_committed_active_rev = Some(post_tx_snap.published_revision);
                            }
                        } else {
                            let _ = self.facade.state_store().try_commit_transition_result(
                                None,
                                |st| {
                                    if self.profile_commit_epoch.load(Ordering::SeqCst) != new_epoch
                                    {
                                        return Err(());
                                    }
                                    let effective_lease = self
                                        .facade
                                        .active_temp_profile_lease_target()
                                        .unwrap_or_else(|| lease_target.clone());
                                    let mut changed = false;
                                    if st.desired.revisions.profile_gen >= tx_generation
                                        && st.desired.active_profile_id == committed_profile.id
                                        && st.desired.active_profile_id != effective_lease
                                    {
                                        st.desired.active_profile_id = effective_lease;
                                        changed = true;
                                    }
                                    if changed {
                                        Ok(())
                                    } else {
                                        Err(())
                                    }
                                },
                            );
                        }
                    } else {
                        let post_tx_snap = self.facade.state_store().load();
                        if post_tx_snap.desired.active_profile_id == committed_profile.id
                            && pre_tx_snap.desired.active_profile_id != committed_profile.id
                        {
                            tx_committed_active_rev = Some(post_tx_snap.published_revision);
                        }
                    }
                }
                if !post_unlock_tx_unknown
                    && tx_report.outcome == ucc_contracts::TxOutcome::Committed
                    && updates_base_profile
                    && committed_base_sync_seq.is_some_and(|expected_seq| {
                        self.base_profile_sync_seq.load(Ordering::SeqCst) != expected_seq
                    })
                    && self.profile_commit_epoch.load(Ordering::SeqCst) == new_epoch
                    && !self.is_tx_journal_blocked()
                {
                    let seq_after = self.base_profile_sync_seq.load(Ordering::SeqCst);
                    let live_base = self.base_profile_id_for_current_power_state();
                    let _ = self
                        .facade
                        .state_store()
                        .try_commit_transition_result(None, |st| {
                            if self.profile_commit_epoch.load(Ordering::SeqCst) != new_epoch
                                || self.base_profile_sync_seq.load(Ordering::SeqCst) != seq_after
                            {
                                return Err(());
                            }
                            if st.desired.base_profile_id != live_base {
                                st.desired.base_profile_id = live_base.clone();
                                Ok(())
                            } else {
                                Err(())
                            }
                        });
                }
                if !post_unlock_tx_unknown && !self.is_tx_journal_blocked() {
                    self.publish_committed_profile_unlocked(
                        committed_profile,
                        temp_profile_op,
                        persist_state_updates,
                        delete_profile_id,
                        target_state_key,
                        emit_signal,
                        new_epoch,
                        tx_committed_active_rev,
                        committed_base_sync_seq,
                    );
                }
            }
            if post_unlock_tx_unknown || self.is_tx_journal_blocked() {
                if tx_durability_unknown {
                    self.facade.mark_journal_durability_unknown();
                }
                {
                    let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
                    if self.profile_commit_epoch.load(Ordering::SeqCst) == new_epoch
                        || self.is_tx_journal_blocked()
                    {
                        self.set_mode_reapply_pending(true);
                        *self.lock_mutex(&self.last_applied_profile_state) = None;
                    }
                }
                self.tick_fans_once_in_place();
                return ApplyOutcome::OutcomeUnknown;
            }
        }
        self.tick_fans_once_in_place();
        ApplyOutcome::Committed
    }

    /// Reconciles active profile, `PowerDeviceController`, `LightbarController`, and D-Bus signals
    /// with physical power supply and `PowerPolicy` state (`M8-RECHECK-04`, `09`, `M8-PROD-09`).
    pub fn reconcile_power_state(&self, force_apply: bool) {
        let _ = self.reconcile_power_state_checked(force_apply, false);
    }

    /// Runs power-state reconciliation and returns `true` if a full profile transaction was
    /// applied cleanly (meaning charging and initial fan tick already ran inside the transaction) (`TA-22`).
    pub(super) fn reconcile_power_state_checked(
        &self,
        force_apply: bool,
        allow_during_resume: bool,
    ) -> bool {
        let lifecycle_allows = || {
            if allow_during_resume {
                self.allows_runtime_resume_reconcile()
            } else {
                self.allows_runtime_mutation()
            }
        };
        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_ec_poisoned()
            || ucc_config::is_read_only_preview()
            || self.is_vendor_unsupported()
            || !lifecycle_allows()
            || self.is_tx_journal_blocked()
        {
            return false;
        }
        if self.nvml_ctgp_reapply_pending.load(Ordering::Relaxed) {
            self.reapply_nvml_ctgp_if_pending(None);
        }
        let phys_src = self.detect_physical_power_source();
        let ac_online = matches!(phys_src, ProfileState::Ac | ProfileState::TypeC);
        self.lock_mutex(&self.lid_controller)
            .update_power_source(self.clock.now(), ac_online);

        let _ = self.expire_due_power_requests();
        let policy_state_dec = self.current_decision_state_for(phys_src);
        let state_str = policy_state_dec.profile_state.as_str();
        let effective_mode = policy_state_dec.effective;
        let pd_rev = self.power_devices.revision();

        let (prev_state_was_some, state_changed) = {
            let guard = self.lock_mutex(&self.last_power_state);
            (guard.is_some(), guard.as_deref() != Some(state_str))
        };
        let prev_effective = *self.lock_mutex(&self.last_effective_mode);
        let effective_changed = prev_effective != Some(effective_mode);
        let wc_uses_effective_fallback = policy_state_dec.profile_state == ProfileState::Wc
            && !self
                .read_rw(&self.settings)
                .state_map
                .get("power_wc")
                .is_some_and(|id| !id.is_empty());
        let effective_profile_changed = wc_uses_effective_fallback && effective_changed;
        if prev_state_was_some && (state_changed || effective_profile_changed) {
            // #55: Revoke power-state-bound TempProfile leases when the physical or effective
            // power state changes (including WC fallback transitions), deferring StateStore
            // commit and ProfileApplied until hardware rollback succeeds.
            let now_ns = self.facade.clock().awake_now().as_nanos();
            let now_boot = self.facade.clock().boot_now();
            let _ = self
                .facade
                .lease_manager()
                .revoke_power_state_bound_dual(now_ns, now_boot);
        }
        // If a non-power-state-bound TempProfile lease survives (e.g. Safety or
        // revoke_on_power_state_change == false), preserve and apply it instead of clobbering
        // hardware with TempProfileOp::Clear; when all leases were revoked, let the single
        // transaction below restore the base profile cleanly without re-entrant double apply.
        let surviving_lease_target = self.facade.active_temp_profile_lease_target();
        let (has_temp_profile, has_legacy_temp_profile, stale_lease_temp_profile) = {
            let guard = self.read_rw(&self.temp_profile_name);
            match guard.as_ref() {
                Some((_, false)) => (true, true, false),
                Some((_, true)) => (true, false, true),
                None => (false, false, false),
            }
        };
        let mode_reapply_pending = self.mode_reapply_pending.load(Ordering::SeqCst);
        let retry_legacy_temp_profile = surviving_lease_target.is_none()
            && has_legacy_temp_profile
            && !state_changed
            && !effective_profile_changed
            && !force_apply
            && mode_reapply_pending;
        // Skip periodic 200ms state_map overwrite while a legacy temporary profile override is
        // active and neither the power state changed nor a forced re-apply was requested, UNLESS
        // `mode_reapply_pending` is latched (e.g. after PartialDegraded or OutcomeUnknown),
        // in which case we retry re-applying the active legacy temporary profile (`R20-R3-01`,
        // `R21-R3-01`). An expired/revoked lease marker `Some((_, true))` must restore base.
        let profile_pending = if surviving_lease_target.is_some()
            || (has_legacy_temp_profile
                && !state_changed
                && !effective_profile_changed
                && !force_apply
                && !retry_legacy_temp_profile)
        {
            false
        } else {
            force_apply
                || state_changed
                || effective_profile_changed
                || mode_reapply_pending
                || stale_lease_temp_profile
                || self.lock_mutex(&self.last_applied_profile_state).as_deref() != Some(state_str)
        };
        let wc_connected = policy_state_dec.water_cooler_connected;
        let policy_json_may_need_commit = {
            let prev_guard = self.lock_mutex(&self.last_policy_json);
            state_changed
                || effective_changed
                || !prev_guard.as_deref().is_some_and(|prev| {
                    policy_json_matches_meta(
                        prev,
                        phys_src.mode_name(),
                        policy_state_dec.revision,
                        wc_connected,
                    )
                })
        };
        let prev_pd_rev = *self.lock_mutex(&self.last_power_device_revision);
        let pd_changed = prev_pd_rev != Some(pd_rev);
        if force_apply {
            *self.lock_mutex(&self.reconcile_backoff) = None;
        } else {
            let mut slot = self.lock_mutex(&self.reconcile_backoff);
            if slot
                .as_ref()
                .is_some_and(|e| e.state_key != state_str || e.effective_mode != effective_mode)
            {
                *slot = None;
            }
        }

        let mut applied_profile_now = false;
        let mut ran_profile_apply = profile_pending;
        if let Some(ref lease_profile_id) = surviving_lease_target {
            let resolved_lease_id = self.resolve_temp_profile_alias(lease_profile_id);
            let temp_matches_lease = matches!(
                self.read_rw(&self.temp_profile_name).as_ref(),
                Some((id, from_lease)) if *from_lease && id == &resolved_lease_id
            );
            if state_changed
                || effective_profile_changed
                || force_apply
                || !temp_matches_lease
                || mode_reapply_pending
            {
                let base_id = self.base_profile_id_for_decision(&policy_state_dec);
                ran_profile_apply = true;
                applied_profile_now = self.apply_reconciled_lease_profile(
                    lease_profile_id,
                    &base_id,
                    allow_during_resume,
                );
            }
        }
        if profile_pending {
            let temp_op = if state_changed
                || effective_profile_changed
                || force_apply
                || stale_lease_temp_profile
            {
                TempProfileOp::Clear
            } else {
                TempProfileOp::Keep
            };
            for attempt in 0..3 {
                if self.write_aborted_by_shutdown()
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || self.is_ec_poisoned()
                    || !lifecycle_allows()
                    || self.is_tx_journal_blocked()
                {
                    break;
                }
                let src = if attempt == 0 {
                    phys_src
                } else {
                    if self.expire_due_power_requests() {
                        self.notify_power_event();
                    }
                    self.detect_physical_power_source()
                };
                let dec = self.current_decision_state_for(src);
                let apply_state = dec.profile_state.as_str().to_string();
                let phys_fallback = dec.effective.as_str().to_string();
                let (target_profile, has_expected_stored) = if retry_legacy_temp_profile {
                    let temp_id = self
                        .read_rw(&self.temp_profile_name)
                        .as_ref()
                        .map(|(id, _)| id.clone())
                        .unwrap_or_default();
                    let matched = {
                        let s = self.read_rw(&self.settings);
                        s.profiles.get(&temp_id).cloned()
                    };
                    match matched {
                        Some(p) => (p, true),
                        None => (self.read_rw(&self.active_profile).clone(), false),
                    }
                } else {
                    let matched = {
                        let s = self.read_rw(&self.settings);
                        s.get_active_profile_for_mode_with_fallback(
                            &apply_state,
                            Some(&phys_fallback),
                        )
                        .cloned()
                    };
                    match matched {
                        Some(p) => (p, true),
                        None => {
                            let cur = self.read_rw(&self.active_profile).clone();
                            let known = self.read_rw(&self.settings).profiles.contains_key(&cur.id);
                            if known {
                                (cur, false)
                            } else {
                                (default_high_performance_profile(), false)
                            }
                        }
                    }
                };
                if !force_apply {
                    let now = self.clock.now();
                    let cur_epoch = self.profile_commit_epoch.load(Ordering::SeqCst);
                    let mut slot = self.lock_mutex(&self.reconcile_backoff);
                    if let Some(entry) = slot.as_ref() {
                        if entry.state_key == apply_state
                            && entry.effective_mode == dec.effective
                            && entry.commit_epoch == cur_epoch
                            && entry.failed_profile == target_profile
                        {
                            if now < entry.next_retry_at {
                                break;
                            }
                        } else {
                            *slot = None;
                        }
                    }
                }
                let pre_apply_epoch = self.profile_commit_epoch.load(Ordering::SeqCst);
                let apply_outcome = if self.facade.allows_claimed_runtime_mutation().is_some() {
                    self.run_arbited_write(
                        ucc_daemon_core::HardwareDomain::Ec,
                        ucc_daemon_core::ArbiterPriority::P2Interactive,
                        || {
                            self.apply_profile_txn_with_resume(
                                &target_profile,
                                prev_state_was_some || state_changed || effective_profile_changed,
                                None,
                                None,
                                None,
                                has_expected_stored.then_some(&target_profile),
                                None,
                                temp_op.clone(),
                                allow_during_resume,
                            )
                        },
                    )
                    .unwrap_or(ApplyOutcome::Failed)
                } else {
                    self.apply_profile_txn_with_resume(
                        &target_profile,
                        prev_state_was_some || state_changed || effective_profile_changed,
                        None,
                        None,
                        None,
                        has_expected_stored.then_some(&target_profile),
                        None,
                        temp_op.clone(),
                        allow_during_resume,
                    )
                };
                match apply_outcome {
                    ApplyOutcome::Committed => {
                        let _pub_guard = self.lock_mutex(&self.hw_reconcile_lock);
                        if self.expire_due_power_requests() {
                            self.notify_power_event();
                        }
                        let dec_now =
                            self.current_decision_state_for(self.detect_physical_power_source());
                        let decision_matches = dec_now.profile_state.as_str() == apply_state;
                        let stored_matches = if retry_legacy_temp_profile {
                            if has_expected_stored {
                                self.read_rw(&self.settings)
                                    .profiles
                                    .get(&target_profile.id)
                                    .is_some_and(|cur| cur == &target_profile)
                            } else {
                                true
                            }
                        } else {
                            let phys_now = dec_now.effective.as_str();
                            let s = self.read_rw(&self.settings);
                            let cur_mapped = s.get_active_profile_for_mode_with_fallback(
                                &apply_state,
                                Some(phys_now),
                            );
                            if has_expected_stored {
                                cur_mapped.is_some_and(|cur| cur == &target_profile)
                            } else {
                                cur_mapped.is_none()
                            }
                        };
                        let temp_state_matches = if retry_legacy_temp_profile {
                            matches!(
                                self.read_rw(&self.temp_profile_name).as_ref(),
                                Some((id, false)) if id == &target_profile.id
                            )
                        } else {
                            self.read_rw(&self.temp_profile_name).is_none()
                        };
                        if decision_matches
                            && stored_matches
                            && self.read_rw(&self.active_profile).id == target_profile.id
                            && temp_state_matches
                        {
                            let reapply_pending = self.mode_reapply_pending.load(Ordering::SeqCst)
                                || self.cooler_suspending.load(Ordering::SeqCst)
                                || self.is_ec_poisoned()
                                || self.is_tx_journal_blocked();
                            if !reapply_pending {
                                *self.lock_mutex(&self.reconcile_backoff) = None;
                                *self.lock_mutex(&self.last_applied_profile_state) =
                                    Some(apply_state);
                                applied_profile_now = true;
                            } else {
                                *self.lock_mutex(&self.last_applied_profile_state) = None;
                                let cur_epoch = self.profile_commit_epoch.load(Ordering::SeqCst);
                                let mut slot = self.lock_mutex(&self.reconcile_backoff);
                                let prev_failures = slot
                                    .as_ref()
                                    .filter(|e| {
                                        e.state_key == apply_state
                                            && e.effective_mode == dec.effective
                                            && e.failed_profile == target_profile
                                    })
                                    .map_or(0, |e| e.consecutive_failures);
                                let failures = prev_failures.saturating_add(1);
                                let shift = failures.saturating_sub(1).min(5);
                                let backoff_ms = (RECONCILE_FAIL_BASE_BACKOFF_MS << shift)
                                    .min(RECONCILE_FAIL_MAX_BACKOFF_MS);
                                *slot = Some(ReconcileFailureBackoff {
                                    consecutive_failures: failures,
                                    next_retry_at: self.clock.now()
                                        + Duration::from_millis(backoff_ms),
                                    state_key: apply_state,
                                    effective_mode: dec.effective,
                                    commit_epoch: cur_epoch,
                                    failed_profile: target_profile.clone(),
                                });
                            }
                            let base_sync_seq = self.base_profile_sync_seq.load(Ordering::SeqCst);
                            let base_id = if retry_legacy_temp_profile {
                                self.base_profile_id_for_decision(&dec_now)
                            } else {
                                target_profile.id.clone()
                            };
                            let should_mark_reconciled = !reapply_pending
                                && !self.is_vendor_unsupported()
                                && !self.facade.needs_temp_fan_curves_reconcile()
                                && (self.startup_degraded.load(Ordering::SeqCst)
                                    || self.facade.is_started_degraded());
                            let commit_epoch = self.profile_commit_epoch.load(Ordering::SeqCst);
                            drop(_pub_guard);
                            let _ = if retry_legacy_temp_profile {
                                self.facade
                                    .commit_reconciled_legacy_temp_profile_with_guards(
                                        &target_profile.id,
                                        &base_id,
                                        reapply_pending,
                                        Some(&self.mode_reapply_pending),
                                        Some((&self.profile_commit_epoch, commit_epoch)),
                                        Some((&self.base_profile_sync_seq, base_sync_seq)),
                                    )
                            } else {
                                self.facade.commit_reconciled_temp_profile_with_guards(
                                    &target_profile.id,
                                    &base_id,
                                    reapply_pending,
                                    Some(&self.mode_reapply_pending),
                                    Some((&self.profile_commit_epoch, commit_epoch)),
                                    Some((&self.base_profile_sync_seq, base_sync_seq)),
                                )
                            };
                            if should_mark_reconciled
                                && !self.write_aborted_by_shutdown()
                                && !self.cooler_suspending.load(Ordering::SeqCst)
                                && self.facade.mark_reconciled().is_ok()
                            {
                                self.mark_startup_degraded(false);
                            }
                            break;
                        }
                        *self.lock_mutex(&self.reconcile_backoff) = None;
                        if matches!(temp_op, TempProfileOp::Keep)
                            && self.read_rw(&self.temp_profile_name).is_some()
                        {
                            break;
                        }
                        *self.lock_mutex(&self.last_applied_profile_state) = None;
                        self.set_mode_reapply_pending(true);
                    }
                    ApplyOutcome::SupersededReconciled => {
                        *self.lock_mutex(&self.reconcile_backoff) = None;
                        applied_profile_now = true;
                        break;
                    }
                    ApplyOutcome::StaleRevision => {
                        *self.lock_mutex(&self.last_applied_profile_state) = None;
                        self.set_mode_reapply_pending(true);
                    }
                    ApplyOutcome::Failed | ApplyOutcome::OutcomeUnknown => {
                        let marked_degraded = {
                            let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
                            if self.profile_commit_epoch.load(Ordering::SeqCst) == pre_apply_epoch {
                                *self.lock_mutex(&self.last_applied_profile_state) = None;
                                self.set_mode_reapply_pending(true);
                                self.defer_facade_partial_degraded();
                                true
                            } else {
                                false
                            }
                        };
                        if marked_degraded {
                            self.flush_pending_facade_partial_degraded();
                        }
                        let cur_epoch = self.profile_commit_epoch.load(Ordering::SeqCst);
                        let mut slot = self.lock_mutex(&self.reconcile_backoff);
                        let prev_failures = slot
                            .as_ref()
                            .filter(|e| {
                                e.state_key == apply_state
                                    && e.effective_mode == dec.effective
                                    && e.commit_epoch == cur_epoch
                                    && e.failed_profile == target_profile
                            })
                            .map_or(0, |e| e.consecutive_failures);
                        let failures = prev_failures.saturating_add(1);
                        let backoff_ms = if failures <= 1 {
                            0
                        } else {
                            let shift = failures.saturating_sub(2).min(5);
                            (RECONCILE_FAIL_BASE_BACKOFF_MS << shift)
                                .min(RECONCILE_FAIL_MAX_BACKOFF_MS)
                        };
                        *slot = Some(ReconcileFailureBackoff {
                            consecutive_failures: failures,
                            next_retry_at: self.clock.now() + Duration::from_millis(backoff_ms),
                            state_key: apply_state,
                            effective_mode: dec.effective,
                            commit_epoch: cur_epoch,
                            failed_profile: target_profile,
                        });
                        break;
                    }
                }
            }
        }

        if self.write_aborted_by_shutdown()
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_ec_poisoned()
            || !lifecycle_allows()
            || self.is_tx_journal_blocked()
        {
            return applied_profile_now;
        }

        let defer_temp_transition_side_effects = profile_pending
            && !applied_profile_now
            && has_temp_profile
            && (state_changed || effective_profile_changed);
        let effective_changed_for_side_effects =
            effective_changed && !defer_temp_transition_side_effects;
        // Re-check whether physical power source, water cooler connection, or power policy
        // changed while the slow profile apply loop ran so a slower reconcile cannot overwrite
        // a newer state or emit stale signals (`V6-03`).
        let snapshot_still_current = !ran_profile_apply
            || (self.detect_physical_power_source() == phys_src
                && self.water_cooler_connected.load(Ordering::SeqCst) == wc_connected
                && self.read_rw(&self.power_policy).revision() == policy_state_dec.revision);
        if !snapshot_still_current {
            return applied_profile_now;
        }

        let state_changed_for_side_effects = state_changed && !defer_temp_transition_side_effects;
        let side_effect_mode = if defer_temp_transition_side_effects {
            prev_effective.unwrap_or(effective_mode)
        } else {
            effective_mode
        };

        if force_apply
            || effective_changed_for_side_effects
            || self.lightbar_mode_reapply_pending.load(Ordering::SeqCst)
        {
            let lb_mode = match side_effect_mode {
                ProfileState::Ac | ProfileState::Wc => LightbarPowerMode::Ac,
                ProfileState::TypeC => LightbarPowerMode::TypeC,
                ProfileState::Bat => LightbarPowerMode::Bat,
            };
            if self.is_hid_lighting_poisoned() {
                self.lightbar_mode_reapply_pending
                    .store(false, Ordering::SeqCst);
                self.set_lightbar_animating(false);
            } else {
                let compute_hard_abort = || {
                    self.write_aborted_by_shutdown()
                        || self.is_ec_poisoned()
                        || self.cooler_suspending.load(Ordering::SeqCst)
                        || self.is_tx_journal_blocked()
                        || self.facade.arbiter().p0_latch_active()
                        || matches!(
                            self.facade.arbiter().ownership(),
                            ucc_contracts::OwnershipState::Fenced(_)
                                | ucc_contracts::OwnershipState::Revoking(_)
                        )
                };
                let free_admitted = matches!(
                    self.facade.arbiter().ownership(),
                    ucc_contracts::OwnershipState::Free
                ) && !self.facade.arbiter().p0_latch_active()
                    && (!self.was_hardware_activated()
                        || (allow_during_resume && self.allows_runtime_resume_reconcile()));
                let lb_res = if free_admitted {
                    self.facade
                        .arbiter()
                        .try_lock_physical_bus_for(
                            ucc_daemon_core::HardwareDomain::HidLighting,
                            super::dbus_impl::ARBITER_WRITE_TIMEOUT,
                        )
                        .map(|_bus| {
                            let hard_abort = compute_hard_abort();
                            if hard_abort || !lifecycle_allows() {
                                if hard_abort
                                    || self.facade.state_store().load().observed.lifecycle
                                        != ucc_contracts::LifecycleState::Resuming
                                {
                                    self.set_lightbar_animating(false);
                                }
                                return (true, None);
                            }
                            if self.is_hid_lighting_poisoned() {
                                return (false, None);
                            }
                            let mut lb = self.lock_mutex(&self.lightbar_ctrl);
                            lb.set_power_mode(lb_mode);
                            (false, Some(lb.is_animating()))
                        })
                } else {
                    self.sync_lightbar_power_mode_arbited(lb_mode, allow_during_resume)
                };
                match lb_res {
                    Some((true, _)) => return applied_profile_now,
                    Some((false, anim)) => {
                        self.lightbar_mode_reapply_pending
                            .store(false, Ordering::SeqCst);
                        self.set_lightbar_animating(anim.unwrap_or(false));
                    }
                    None => {
                        let hard_abort = compute_hard_abort();
                        if hard_abort || !lifecycle_allows() {
                            if hard_abort
                                || self.facade.state_store().load().observed.lifecycle
                                    != ucc_contracts::LifecycleState::Resuming
                            {
                                self.set_lightbar_animating(false);
                            }
                            return applied_profile_now;
                        }
                        self.lightbar_mode_reapply_pending
                            .store(!self.is_hid_lighting_poisoned(), Ordering::SeqCst);
                        if self.is_hid_lighting_poisoned() {
                            self.set_lightbar_animating(false);
                        }
                    }
                }
            }
        }
        let snapshot_still_current_now = || {
            self.detect_physical_power_source() == phys_src
                && self.water_cooler_connected.load(Ordering::SeqCst) == wc_connected
                && self.read_rw(&self.power_policy).revision() == policy_state_dec.revision
        };
        if !snapshot_still_current_now() {
            return applied_profile_now;
        }

        if !defer_temp_transition_side_effects && (force_apply || effective_changed) {
            let policy_guard = self.read_rw(&self.power_policy);
            let mut guard = self.lock_mutex(&self.last_effective_mode);
            if policy_guard.revision() != policy_state_dec.revision
                || self.detect_physical_power_source() != phys_src
                || self.water_cooler_connected.load(Ordering::SeqCst) != wc_connected
            {
                return applied_profile_now;
            }
            *guard = Some(effective_mode);
        }

        if state_changed_for_side_effects {
            let policy_guard = self.read_rw(&self.power_policy);
            let mut guard = self.lock_mutex(&self.last_power_state);
            if policy_guard.revision() != policy_state_dec.revision
                || self.detect_physical_power_source() != phys_src
                || self.water_cooler_connected.load(Ordering::SeqCst) != wc_connected
            {
                return applied_profile_now;
            }
            let still_changed = guard.as_deref() != Some(state_str);
            let was_some = guard.is_some();
            if still_changed {
                *guard = Some(state_str.to_string());
            }
            drop(guard);
            drop(policy_guard);
            if still_changed && was_some {
                self.emit_signal(DbusSignalEvent::PowerStateChanged {
                    state: state_str.to_string(),
                });
            }
        }

        let mark_pd_dirty_if_unchanged = || {
            let mut guard = self.lock_mutex(&self.last_power_device_revision);
            if *guard == prev_pd_rev {
                *guard = prev_pd_rev.map(|_| pd_rev.wrapping_sub(1));
            }
        };

        let cpu_policy_pending =
            *self.lock_mutex(&self.cpu_policy_applied_rev) != Some(side_effect_mode);
        if force_apply || effective_changed_for_side_effects || pd_changed || cpu_policy_pending {
            if force_apply || effective_changed_for_side_effects || pd_changed {
                if self.write_aborted_by_shutdown()
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || self.is_ec_poisoned()
                    || !lifecycle_allows()
                    || self.is_tx_journal_blocked()
                {
                    mark_pd_dirty_if_unchanged();
                    return applied_profile_now;
                }
                if self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice) {
                    mark_pd_dirty_if_unchanged();
                } else {
                    let apply_pd = || {
                        let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
                        if self.write_aborted_by_shutdown()
                            || self.cooler_suspending.load(Ordering::SeqCst)
                            || self.is_ec_poisoned()
                            || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsDevice)
                            || !lifecycle_allows()
                            || self.is_tx_journal_blocked()
                        {
                            mark_pd_dirty_if_unchanged();
                            return;
                        }
                        if self.power_devices.revision() != pd_rev || !snapshot_still_current_now()
                        {
                            mark_pd_dirty_if_unchanged();
                            return;
                        }
                        self.power_devices.apply(side_effect_mode.mode_name());
                        let should_emit = {
                            let mut guard = self.lock_mutex(&self.last_power_device_revision);
                            let cur_prev = *guard;
                            *guard = Some(pd_rev);
                            cur_prev.is_some()
                                && (cur_prev != Some(pd_rev) || effective_changed_for_side_effects)
                        };
                        if should_emit {
                            self.emit_signal(DbusSignalEvent::PowerDeviceStatusChanged {
                                json: self.power_devices.status().to_string(),
                            });
                        }
                    };
                    if self.facade.allows_claimed_runtime_mutation().is_some() {
                        if self
                            .run_arbited_write(
                                ucc_daemon_core::HardwareDomain::SysfsDevice,
                                ucc_daemon_core::ArbiterPriority::P2Interactive,
                                apply_pd,
                            )
                            .is_none()
                        {
                            mark_pd_dirty_if_unchanged();
                        }
                    } else {
                        apply_pd();
                    }
                }
            }
            if !applied_profile_now || cpu_policy_pending {
                if self.write_aborted_by_shutdown()
                    || self.cooler_suspending.load(Ordering::SeqCst)
                    || self.is_ec_poisoned()
                    || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu)
                    || !lifecycle_allows()
                    || self.is_tx_journal_blocked()
                    || self.in_flight_profile_txs.load(Ordering::SeqCst) > 0
                {
                    return applied_profile_now;
                }
                let apply_cpu = || {
                    let _reconcile_guard = self.lock_mutex(&self.hw_reconcile_lock);
                    if self.write_aborted_by_shutdown()
                        || self.cooler_suspending.load(Ordering::SeqCst)
                        || self.is_ec_poisoned()
                        || self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu)
                        || !lifecycle_allows()
                        || self.is_tx_journal_blocked()
                        || self.in_flight_profile_txs.load(Ordering::SeqCst) > 0
                    {
                        return false;
                    }
                    if *self.lock_mutex(&self.cpu_policy_applied_rev) != Some(side_effect_mode) {
                        let current_active = self.read_rw(&self.active_profile).clone();
                        match self.apply_cpu_settings(&current_active) {
                            Ok(res) if res.fully_applied => {
                                *self.lock_mutex(&self.cpu_policy_applied_rev) =
                                    Some(side_effect_mode);
                            }
                            _ => {
                                *self.lock_mutex(&self.cpu_policy_applied_rev) = None;
                            }
                        }
                    }
                    true
                };
                let ran_cpu = if self.facade.allows_claimed_runtime_mutation().is_some() {
                    self.run_arbited_write(
                        ucc_daemon_core::HardwareDomain::SysfsCpu,
                        ucc_daemon_core::ArbiterPriority::P2Interactive,
                        apply_cpu,
                    )
                    .unwrap_or(false)
                } else {
                    apply_cpu()
                };
                if !ran_cpu {
                    return applied_profile_now;
                }
                self.flush_pending_facade_partial_degraded();
            }
        }

        if policy_json_may_need_commit && self.detect_physical_power_source() == phys_src {
            let policy_guard = self.read_rw(&self.power_policy);
            let mut last = self.lock_mutex(&self.last_policy_json);
            if policy_guard.revision() == policy_state_dec.revision
                && self.water_cooler_connected.load(Ordering::SeqCst) == wc_connected
            {
                let policy_json = policy_guard
                    .evaluate_redacted(phys_src, wc_connected)
                    .status
                    .to_string();
                let had_prev = last.is_some();
                if last.as_deref() != Some(policy_json.as_str()) {
                    *last = Some(policy_json.clone());
                    drop(last);
                    drop(policy_guard);
                    if had_prev {
                        self.emit_signal(DbusSignalEvent::PowerPolicyChanged { json: policy_json });
                    }
                }
            }
        }
        applied_profile_now
    }

    fn sync_saved_profile_wc_flag(&self, wc_on: bool, prev_enabled: bool) {
        if self.is_tx_journal_blocked() {
            return;
        }
        let mut new_enabled = prev_enabled;
        let committed = self.update_settings_with_commit(
            |s| {
                s.water_cooler_enabled = Some(wc_on);
                Some(())
            },
            || {
                if self.is_tx_journal_blocked() {
                    return;
                }
                self.water_cooler_user_disabled
                    .store(!wc_on, Ordering::SeqCst);
                new_enabled = if self.water_cooler_available.load(Ordering::SeqCst) {
                    self.water_cooler_enabled.store(wc_on, Ordering::SeqCst);
                    wc_on
                } else {
                    self.water_cooler_enabled.load(Ordering::SeqCst)
                };
            },
        );
        if committed.is_some()
            && !self.is_tx_journal_blocked()
            && new_enabled != prev_enabled
            && self.water_cooler_enabled.load(Ordering::SeqCst) == new_enabled
        {
            self.emit_signal(DbusSignalEvent::WaterCoolerStatusChanged {
                status: if new_enabled { "enabled" } else { "disabled" }.to_string(),
            });
        }
    }

    pub(super) fn persist_or_reapply_custom_profile(
        &self,
        profile_json: &str,
        require_existing: bool,
    ) -> bool {
        if ucc_config::is_read_only_preview()
            || self.shutting_down.load(Ordering::SeqCst)
            || !self.allows_runtime_mutation()
            || self.is_tx_journal_blocked()
            || profile_json.len() > MAX_PROFILE_JSON_BYTES
        {
            return false;
        }
        let prof = match serde_json::from_str::<UccProfile>(profile_json) {
            Ok(mut p) => {
                if !require_existing && p.id.trim().is_empty() {
                    let seq = self
                        .next_custom_profile_seq
                        .fetch_add(1, Ordering::SeqCst)
                        .wrapping_add(1);
                    p.id = format!("custom_{}_{}", unix_ms(), seq);
                }
                p
            }
            Err(_) if !require_existing => {
                let Ok(mut val) = serde_json::from_str::<serde_json::Value>(profile_json) else {
                    return false;
                };
                let Some(obj) = val.as_object_mut() else {
                    return false;
                };
                let id_is_empty = match obj.get("id") {
                    None | Some(serde_json::Value::Null) => true,
                    Some(serde_json::Value::String(s)) => s.trim().is_empty(),
                    _ => false,
                };
                if !id_is_empty {
                    return false;
                }
                let seq = self
                    .next_custom_profile_seq
                    .fetch_add(1, Ordering::SeqCst)
                    .wrapping_add(1);
                obj.insert(
                    "id".to_string(),
                    serde_json::Value::String(format!("custom_{}_{}", unix_ms(), seq)),
                );
                let Ok(p) = serde_json::from_value::<UccProfile>(val) else {
                    return false;
                };
                p
            }
            Err(_) => return false,
        };
        if prof.id.trim().is_empty()
            || !ucc_dbus::is_valid_profile_label(&prof.id)
            || !ucc_dbus::is_valid_profile_label(&prof.name)
            || super::profile_readback::is_builtin_profile_id(&prof.id)
            || super::profile_readback::is_builtin_profile_name(&prof.name)
            || prof.validate().is_err()
        {
            return false;
        }
        {
            let settings = self.read_rw(&self.settings);
            if require_existing && !settings.profiles.contains_key(&prof.id) {
                return false;
            }
            if !settings.profiles.contains_key(&prof.id) {
                let custom_count = settings
                    .profiles
                    .keys()
                    .filter(|id| !super::profile_readback::is_builtin_profile_id(id))
                    .count();
                if custom_count >= MAX_CUSTOM_PROFILES {
                    return false;
                }
            }
        }

        for _attempt in 0..4 {
            if self.shutting_down.load(Ordering::SeqCst) {
                return false;
            }
            if self.read_rw(&self.active_profile).id == prof.id {
                let Some(_op_guard) = self.enter_hardware_op() else {
                    return false;
                };
                if self.read_rw(&self.active_profile).id == prof.id {
                    let prev_stored_wc = self
                        .read_rw(&self.settings)
                        .profiles
                        .get(&prof.id)
                        .map(|p| p.fan.enable_water_cooler);
                    let prev_wc_enabled = self.water_cooler_enabled.load(Ordering::SeqCst);
                    match self.apply_profile_internal(
                        &prof,
                        true,
                        None,
                        None,
                        Some((&prof, require_existing)),
                        None,
                        TempProfileOp::Keep,
                    ) {
                        ApplyOutcome::Committed => {
                            // Only allow false -> true water-cooler enablement here; disabling
                            // an active water cooler must go through EnableWaterCooler(false)
                            // under ManageHardware privilege.
                            if prof.fan.enable_water_cooler && prev_stored_wc != Some(true) {
                                let active_applied_wc = {
                                    let active = self.read_rw(&self.active_profile);
                                    active.id == prof.id && active.fan.enable_water_cooler
                                };
                                if active_applied_wc {
                                    self.sync_saved_profile_wc_flag(true, prev_wc_enabled);
                                }
                            }
                            if self.facade.needs_temp_fan_curves_reconcile() {
                                self.notify_power_event();
                            }
                            return true;
                        }
                        ApplyOutcome::SupersededReconciled | ApplyOutcome::StaleRevision => {
                            continue;
                        }
                        ApplyOutcome::Failed | ApplyOutcome::OutcomeUnknown => return false,
                    }
                }
            }

            let Some(_op_guard) = self.enter_hardware_op() else {
                return false;
            };
            let _guard = self.lock_mutex(&self.hw_reconcile_lock);
            if self.write_aborted_by_shutdown()
                || !self.allows_runtime_mutation()
                || self.is_tx_journal_blocked()
            {
                return false;
            }
            if self.read_rw(&self.active_profile).id == prof.id {
                continue;
            }
            let (persisted_opt, durability_unknown) = self.update_settings_with_commit_deferred(
                |s| {
                    if require_existing && !s.profiles.contains_key(&prof.id) {
                        return None;
                    }
                    if !s.profiles.contains_key(&prof.id) {
                        let custom_count = s
                            .profiles
                            .keys()
                            .filter(|id| !super::profile_readback::is_builtin_profile_id(id))
                            .count();
                        if custom_count >= MAX_CUSTOM_PROFILES {
                            return None;
                        }
                    }
                    s.profiles.insert(prof.id.clone(), prof.clone());
                    Some(())
                },
                || {},
            );
            drop(_guard);
            if durability_unknown {
                self.facade.mark_journal_durability_unknown();
            }
            return persisted_opt.is_some() && !self.is_tx_journal_blocked();
        }
        false
    }

    /// Returns `(deleted, should_reconcile_leases)` so the caller can run lease
    /// reconciliation *after* releasing `HardwareArbiter(Ec)` (avoiding AB-BA lock
    /// inversion with `ActionExecutor::fan_curves_io_lock`).
    pub(super) fn delete_custom_profile_impl(&self, profile_id: &str) -> (bool, bool) {
        if ucc_config::is_read_only_preview()
            || self.shutting_down.load(Ordering::SeqCst)
            || !self.allows_runtime_mutation()
            || self.is_tx_journal_blocked()
        {
            return (false, false);
        }
        if super::profile_readback::is_builtin_profile_id(profile_id) {
            return (false, false);
        }
        let fallback_id = default_office_profile().id;

        for _attempt in 0..4 {
            if self.shutting_down.load(Ordering::SeqCst) {
                return (false, false);
            }
            let prev_active = self.read_rw(&self.active_profile).clone();
            if prev_active.id == profile_id {
                let Some(_op_guard) = self.enter_hardware_op() else {
                    return (false, false);
                };
                if !self
                    .read_rw(&self.settings)
                    .profiles
                    .contains_key(profile_id)
                {
                    return (false, false);
                }
                if self.expire_due_power_requests() {
                    self.notify_power_event();
                }
                let decision = self.current_decision();
                let apply_state = decision.profile_state.as_str().to_string();
                let (fallback_profile, fallback_from_settings) = {
                    let mut sim = self.read_rw(&self.settings).clone();
                    sim.profiles.remove(profile_id);
                    for target in sim.state_map.values_mut() {
                        if target == profile_id {
                            *target = fallback_id.clone();
                        }
                    }
                    match sim.get_active_profile_for_mode_with_fallback(
                        &apply_state,
                        Some(decision.effective.as_str()),
                    ) {
                        Some(p) => (p.clone(), true),
                        None => (default_office_profile(), false),
                    }
                };
                let expected_fallback = fallback_from_settings.then_some(&fallback_profile);
                let mut deleted_name: Option<String> = None;
                match self.apply_profile_txn_with_deleted_name(
                    &fallback_profile,
                    true,
                    None,
                    Some(&apply_state),
                    None,
                    expected_fallback,
                    Some(profile_id),
                    TempProfileOp::Clear,
                    false,
                    Some(&mut deleted_name),
                ) {
                    ApplyOutcome::Committed => {
                        let mut revoked_leases =
                            self.facade.revoke_temp_profile_leases_for_profile(
                                profile_id,
                                deleted_name.as_deref().or(Some(prev_active.name.as_str())),
                            );
                        if deleted_name
                            .as_deref()
                            .is_some_and(|n| !n.eq_ignore_ascii_case(&prev_active.name))
                        {
                            revoked_leases += self.facade.revoke_temp_profile_leases_for_profile(
                                profile_id,
                                Some(prev_active.name.as_str()),
                            );
                        }
                        return (true, revoked_leases > 0);
                    }
                    ApplyOutcome::StaleRevision | ApplyOutcome::SupersededReconciled => continue,
                    ApplyOutcome::Failed | ApplyOutcome::OutcomeUnknown => return (false, false),
                }
            }

            let Some(_op_guard) = self.enter_hardware_op() else {
                return (false, false);
            };
            let _guard = self.lock_mutex(&self.hw_reconcile_lock);
            if self.write_aborted_by_shutdown()
                || !self.allows_runtime_mutation()
                || self.is_tx_journal_blocked()
            {
                return (false, false);
            }
            if self.read_rw(&self.active_profile).id == profile_id {
                continue;
            }
            {
                let stored_name = self
                    .read_rw(&self.settings)
                    .profiles
                    .get(profile_id)
                    .map(|p| p.name.clone());
                if self
                    .facade
                    .has_active_safety_temp_profile_lease_for(profile_id, stored_name.as_deref())
                {
                    return (false, false);
                }
            }
            let mut base_changed = false;
            let mut pending_base_sync: Option<(String, u64)> = None;
            let (removed_name, durability_unknown) = self.update_settings_with_commit_deferred(
                |s| {
                    let removed = s.profiles.remove(profile_id)?;
                    for target in s.state_map.values_mut() {
                        if target == profile_id {
                            *target = fallback_id.clone();
                        }
                    }
                    Some(removed.name)
                },
                || {
                    let next_base = self.base_profile_id_for_current_power_state();
                    let pre_snap = self.facade.state_store().load();
                    base_changed = next_base != pre_snap.desired.base_profile_id;
                    let has_active_override =
                        self.facade.active_temp_profile_lease_target().is_some()
                            || self.read_rw(&self.temp_profile_name).is_some()
                            || pre_snap.desired.active_profile_id
                                != pre_snap.desired.base_profile_id;
                    let sync_seq = self
                        .base_profile_sync_seq
                        .fetch_add(1, Ordering::SeqCst)
                        .wrapping_add(1);
                    if base_changed && has_active_override && !self.is_tx_journal_blocked() {
                        pending_base_sync = Some((next_base, sync_seq));
                    }
                },
            );
            if durability_unknown || self.is_tx_journal_blocked() {
                drop(_guard);
                if durability_unknown {
                    self.facade.mark_journal_durability_unknown();
                }
                return (false, false);
            }
            if let Some(removed_name) = removed_name {
                {
                    let mut temp = self.write_rw(&self.temp_profile_name);
                    if temp.as_ref().map(|(id, _)| id.as_str()) == Some(profile_id) {
                        *temp = None;
                    }
                }
                if self.expire_due_power_requests() {
                    self.notify_power_event();
                }
                if base_changed {
                    *self.lock_mutex(&self.last_applied_profile_state) = None;
                }
                let revoked_leases = self.facade.revoke_temp_profile_leases_for_profile(
                    profile_id,
                    Some(removed_name.as_str()),
                );
                let commit_epoch = self.profile_commit_epoch.load(Ordering::SeqCst);
                drop(_guard);
                if let Some((next_base, sync_seq)) = pending_base_sync {
                    if !self.is_tx_journal_blocked() {
                        let _ =
                            self.facade
                                .state_store()
                                .try_commit_transition_result(None, |st| {
                                    if self.profile_commit_epoch.load(Ordering::SeqCst)
                                        != commit_epoch
                                        || self.base_profile_sync_seq.load(Ordering::SeqCst)
                                            != sync_seq
                                    {
                                        return Err(());
                                    }
                                    let mut changed = false;
                                    if st.desired.base_profile_id != next_base {
                                        st.desired.base_profile_id = next_base.clone();
                                        changed = true;
                                    }
                                    if let Some(live_lease) =
                                        self.facade.active_temp_profile_lease_target()
                                    {
                                        if st.desired.active_profile_id != live_lease {
                                            st.desired.active_profile_id = live_lease;
                                            changed = true;
                                        }
                                    }
                                    if changed {
                                        Ok(())
                                    } else {
                                        Err(())
                                    }
                                });
                    }
                }
                if base_changed {
                    self.notify_power_event();
                }
                return (true, revoked_leases > 0);
            }
            return (false, false);
        }
        (false, false)
    }
}

const JOURNAL_RES_ACTIVE: &str = "profile:active";
const JOURNAL_RES_SETTINGS: &str = "profile:settings";
const JOURNAL_RES_FAN_DEVICE: &str = "profile:fan_device";

thread_local! {
    static INJECT_NEXT_SETTINGS_DURABILITY_UNCERTAIN: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// RAII guard declared before `hw_reconcile_lock` to publish any deferred
/// `durability_unknown` latch to `StateStore` strictly after outer locks drop (`W11-01`).
struct DeferredJournalDurabilityFlush<'a>(&'a crate::facade::UccdFacade);

impl Drop for DeferredJournalDurabilityFlush<'_> {
    fn drop(&mut self) {
        self.0.flush_deferred_journal_durability_unknown();
    }
}

struct DurableProfileJournalGuard<'a> {
    journal: &'a ucc_daemon_core::TxJournal,
    io_lock: &'a std::sync::Mutex<(usize, bool)>,
    facade: &'a crate::facade::UccdFacade,
    tx_id: u64,
    entries: Vec<ucc_contracts::JournalEntry>,
    inner: Option<ucc_daemon_core::JournalTransactionGuard<'a>>,
    in_flight_counted: bool,
}

impl DurableProfileJournalGuard<'_> {
    /// Persists a durable unresolved `Dispatched` fence via shared
    /// `ucc_daemon_core::JournalTransactionGuard::mark_dispatched` before replacing
    /// `settings.json` so journal write failures abort before rename and post-fence
    /// rename/fsync failures remain unresolved across daemon restarts (`#57`, `#76`, `A1-RC-002`).
    fn record_in_flight(&mut self) -> bool {
        let Some(ref mut guard) = self.inner else {
            return true;
        };
        if guard.is_dispatched() {
            return true;
        }
        if self.facade.is_profile_journal_blocked() {
            return false;
        }
        let mut io_state = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(err) = guard.mark_dispatched() {
            io_state.1 = false;
            drop(io_state);
            warn!(
                tx_id = self.tx_id,
                error = %err,
                "Failed to persist Dispatched TxJournal commit fence; latching durability_unknown"
            );
            self.facade.defer_journal_durability_unknown();
            false
        } else {
            for entry in &mut self.entries {
                entry.state = ucc_contracts::WriteState::Dispatched;
            }
            true
        }
    }

    /// Marks a single per-resource stage (e.g. `profile:settings`) as `ConfirmedApplied`
    /// while leaving remaining stages unresolved until the transaction completes (`UCC-05`).
    fn record_stage_applied(&mut self, resource: &str) -> bool {
        if self.inner.is_none() {
            return true;
        }
        if !self.record_in_flight() {
            return false;
        }
        let Some(entry) = self.entries.iter_mut().find(|e| e.resource.0 == resource) else {
            return true;
        };
        if entry.state == ucc_contracts::WriteState::ConfirmedApplied {
            return true;
        }
        let mut updated = entry.clone();
        updated.state = ucc_contracts::WriteState::ConfirmedApplied;
        let mut io_state = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(err) = self.journal.append_durable_batch(self.tx_id, &[updated]) {
            io_state.1 = false;
            drop(io_state);
            warn!(
                tx_id = self.tx_id,
                resource,
                error = %err,
                "Failed to persist per-resource TxJournal stage completion; latching durability_unknown"
            );
            self.facade.defer_journal_durability_unknown();
            false
        } else {
            entry.state = ucc_contracts::WriteState::ConfirmedApplied;
            true
        }
    }

    fn is_stage_applied(&self, resource: &str) -> bool {
        self.entries.iter().any(|e| {
            e.resource.0 == resource && e.state == ucc_contracts::WriteState::ConfirmedApplied
        })
    }

    fn finish_with_states(
        &mut self,
        active_state: ucc_contracts::WriteState,
        settings_state: ucc_contracts::WriteState,
        fan_device_state: ucc_contracts::WriteState,
    ) -> bool {
        use ucc_contracts::WriteState;
        let Some(mut guard) = self.inner.take() else {
            return true;
        };
        let mut io_state = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        let state_for = |resource: &str| match resource {
            JOURNAL_RES_ACTIVE => active_state,
            JOURNAL_RES_SETTINGS => settings_state,
            JOURNAL_RES_FAN_DEVICE => fan_device_state,
            _ => active_state,
        };

        // Enforce 1-hop `WriteState::can_transition_to` DAG transitions before calling
        // `JournalTransactionGuard::finish` (`A1-RC-002` / `C05` / `UCC-05`).
        let needs_dispatch = !guard.is_dispatched()
            && self.entries.iter().any(|entry| {
                !matches!(
                    state_for(&entry.resource.0),
                    WriteState::ConfirmedNotApplied | WriteState::Superseded
                )
            });
        if needs_dispatch {
            if let Err(err) = guard.mark_dispatched() {
                if self.in_flight_counted {
                    io_state.0 = io_state.0.saturating_sub(1);
                    self.in_flight_counted = false;
                }
                io_state.1 = false;
                drop(io_state);
                warn!(
                    tx_id = self.tx_id,
                    error = %err,
                    "Failed to persist Dispatched transition before terminal TxJournal record; latching durability_unknown"
                );
                self.facade.defer_journal_durability_unknown();
                return false;
            }
            for entry in &mut self.entries {
                entry.state = WriteState::Dispatched;
            }
        }

        let mut inter_batch: Vec<ucc_contracts::JournalEntry> = Vec::new();
        let mut final_states: Vec<WriteState> = Vec::with_capacity(self.entries.len());
        for entry in &self.entries {
            let mut target = state_for(&entry.resource.0);
            // Never emit an illegal ConfirmedApplied -> OutcomeUnknown transition for a stage
            // that was already durably recorded as ConfirmedApplied.
            if entry.state == WriteState::ConfirmedApplied && target == WriteState::OutcomeUnknown {
                target = WriteState::ConfirmedApplied;
            }
            let hops: &[WriteState] = match (entry.state, target) {
                (WriteState::Dispatched, WriteState::Superseded) => &[WriteState::OutcomeUnknown],
                (
                    WriteState::Dispatched,
                    WriteState::Compensated
                    | WriteState::CompensationFailed
                    | WriteState::CompensationUnknown
                    | WriteState::CompensationConflict,
                ) => &[WriteState::OutcomeUnknown, WriteState::CompensationPending],
                (
                    WriteState::ConfirmedApplied,
                    WriteState::Compensated
                    | WriteState::CompensationFailed
                    | WriteState::CompensationUnknown
                    | WriteState::CompensationConflict,
                ) => &[WriteState::CompensationPending],
                _ => &[],
            };
            for &hop in hops {
                let mut e = entry.clone();
                e.state = hop;
                inter_batch.push(e);
            }
            final_states.push(target);
        }

        if !inter_batch.is_empty() {
            if let Err(err) = self.journal.append_durable_batch(self.tx_id, &inter_batch) {
                if self.in_flight_counted {
                    io_state.0 = io_state.0.saturating_sub(1);
                    self.in_flight_counted = false;
                }
                io_state.1 = false;
                drop(io_state);
                warn!(
                    tx_id = self.tx_id,
                    error = %err,
                    "Failed to persist intermediate TxJournal DAG transition; latching durability_unknown"
                );
                self.facade.defer_journal_durability_unknown();
                return false;
            }
        }

        for (entry, target) in self.entries.iter_mut().zip(final_states) {
            entry.state = target;
        }
        if let Err(err) = guard.finish(&self.entries) {
            if self.in_flight_counted {
                io_state.0 = io_state.0.saturating_sub(1);
                self.in_flight_counted = false;
            }
            io_state.1 = false;
            drop(io_state);
            warn!(
                tx_id = self.tx_id,
                error = %err,
                "Failed to persist terminal TxJournal outcome record; latching durability_unknown"
            );
            self.facade.defer_journal_durability_unknown();
            false
        } else {
            // Unconditionally decrement the in-flight counter; preservation of unresolved
            // crash-recovery records is guaranteed by `!self.is_tx_journal_blocked()`
            // and `r.unresolved_tx_ids.is_empty()` inside `replay_and_recover()`.
            if self.in_flight_counted {
                io_state.0 = io_state.0.saturating_sub(1);
                self.in_flight_counted = false;
            }
            if io_state.0 == 0
                && !self.facade.is_profile_journal_blocked()
                && !ucc_config::is_read_only_preview()
                && std::fs::symlink_metadata(self.journal.path())
                    .map(|m| {
                        m.is_file() && m.len() >= (ucc_daemon_core::MAX_JOURNAL_BYTES / 2) as u64
                    })
                    .unwrap_or(false)
            {
                if let Ok(r) = self.journal.replay_and_recover() {
                    if r.unresolved_tx_ids.is_empty() {
                        if let Err(err) = self.journal.compact(&[]) {
                            tracing::warn!(error = %err, "failed to compact profile journal");
                        }
                    }
                }
            }
            true
        }
    }

    /// Atomically finalizes a deferred-by-active-lease transaction where `profile:settings`
    /// was already durably applied (`ConfirmedApplied`) while hardware stages were rolled
    /// back (`Compensated`). Holds `io_lock` across the terminal write and the single-fsync
    /// covering `profile:settings` `ConfirmedApplied` record so no concurrent transaction
    /// can interleave and no second `DurableProfileJournalGuard` is opened (`P1-13`).
    fn finish_deferred_settings_applied(
        &mut self,
        settings_tx_id: u64,
        target_profile_id: &str,
    ) -> bool {
        use ucc_contracts::WriteState;
        let Some(mut guard) = self.inner.take() else {
            return true;
        };
        let mut io_state = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        let state_for = |resource: &str| match resource {
            JOURNAL_RES_SETTINGS => WriteState::ConfirmedApplied,
            _ => WriteState::Compensated,
        };
        let needs_dispatch = !guard.is_dispatched()
            && self.entries.iter().any(|entry| {
                !matches!(
                    state_for(&entry.resource.0),
                    WriteState::ConfirmedNotApplied | WriteState::Superseded
                )
            });
        if needs_dispatch {
            if let Err(err) = guard.mark_dispatched() {
                if self.in_flight_counted {
                    io_state.0 = io_state.0.saturating_sub(1);
                    self.in_flight_counted = false;
                }
                io_state.1 = false;
                drop(io_state);
                warn!(
                    tx_id = self.tx_id,
                    error = %err,
                    "Failed to persist Dispatched transition before deferred lease finalization; latching durability_unknown"
                );
                self.facade.defer_journal_durability_unknown();
                return false;
            }
            for entry in &mut self.entries {
                entry.state = WriteState::Dispatched;
            }
        }

        let mut inter_batch: Vec<ucc_contracts::JournalEntry> = Vec::new();
        let mut final_states: Vec<WriteState> = Vec::with_capacity(self.entries.len());
        for entry in &self.entries {
            let mut target = state_for(&entry.resource.0);
            if entry.state == WriteState::ConfirmedApplied && target == WriteState::OutcomeUnknown {
                target = WriteState::ConfirmedApplied;
            }
            let hops: &[WriteState] = match (entry.state, target) {
                (WriteState::Dispatched, WriteState::Superseded) => &[WriteState::OutcomeUnknown],
                (
                    WriteState::Dispatched,
                    WriteState::Compensated
                    | WriteState::CompensationFailed
                    | WriteState::CompensationUnknown
                    | WriteState::CompensationConflict,
                ) => &[WriteState::OutcomeUnknown, WriteState::CompensationPending],
                (
                    WriteState::ConfirmedApplied,
                    WriteState::Compensated
                    | WriteState::CompensationFailed
                    | WriteState::CompensationUnknown
                    | WriteState::CompensationConflict,
                ) => &[WriteState::CompensationPending],
                _ => &[],
            };
            for &hop in hops {
                let mut e = entry.clone();
                e.state = hop;
                inter_batch.push(e);
            }
            final_states.push(target);
        }
        if !inter_batch.is_empty() {
            if let Err(err) = self.journal.append_durable_batch(self.tx_id, &inter_batch) {
                if self.in_flight_counted {
                    io_state.0 = io_state.0.saturating_sub(1);
                    self.in_flight_counted = false;
                }
                io_state.1 = false;
                drop(io_state);
                warn!(
                    tx_id = self.tx_id,
                    error = %err,
                    "Failed to persist intermediate deferred lease DAG transition; latching durability_unknown"
                );
                self.facade.defer_journal_durability_unknown();
                return false;
            }
        }

        for (entry, target) in self.entries.iter_mut().zip(final_states) {
            entry.state = target;
        }
        if let Err(err) = guard.finish(&self.entries) {
            if self.in_flight_counted {
                io_state.0 = io_state.0.saturating_sub(1);
                self.in_flight_counted = false;
            }
            io_state.1 = false;
            drop(io_state);
            warn!(
                tx_id = self.tx_id,
                error = %err,
                "Failed to persist terminal deferred lease TxJournal outcome; latching durability_unknown"
            );
            self.facade.defer_journal_durability_unknown();
            false
        } else {
            let settings_entry = self
                .entries
                .iter()
                .find(|e| e.resource.0 == JOURNAL_RES_SETTINGS);
            let expected_rev = settings_entry.map(|e| e.expected_resource_rev).unwrap_or(0);
            let baseline_value = settings_entry
                .map(|e| e.baseline_value.clone())
                .unwrap_or_else(|| ucc_contracts::ResourceValue::Text(String::new()));
            let target_value = ucc_contracts::ResourceValue::Text(target_profile_id.to_string());
            let mk = |state| ucc_contracts::JournalEntry {
                op_id: ucc_contracts::OpId(1),
                resource: ucc_contracts::ResourceKey::new(JOURNAL_RES_SETTINGS),
                expected_resource_rev: expected_rev,
                baseline_value: baseline_value.clone(),
                target_value: target_value.clone(),
                state,
            };
            let covering = [
                mk(WriteState::NotStarted),
                mk(WriteState::Dispatched),
                mk(WriteState::ConfirmedApplied),
            ];
            if let Err(err) = self.journal.append_durable_batch(settings_tx_id, &covering) {
                if self.in_flight_counted {
                    io_state.0 = io_state.0.saturating_sub(1);
                    self.in_flight_counted = false;
                }
                io_state.1 = false;
                drop(io_state);
                warn!(
                    tx_id = settings_tx_id,
                    error = %err,
                    "Failed to persist covering settings ConfirmedApplied TxJournal record; latching durability_unknown"
                );
                self.facade.defer_journal_durability_unknown();
                return false;
            }
            if self.in_flight_counted {
                io_state.0 = io_state.0.saturating_sub(1);
                self.in_flight_counted = false;
            }
            if io_state.0 == 0
                && !self.facade.is_profile_journal_blocked()
                && !ucc_config::is_read_only_preview()
                && std::fs::symlink_metadata(self.journal.path())
                    .map(|m| {
                        m.is_file() && m.len() >= (ucc_daemon_core::MAX_JOURNAL_BYTES / 2) as u64
                    })
                    .unwrap_or(false)
            {
                if let Ok(r) = self.journal.replay_and_recover() {
                    if r.unresolved_tx_ids.is_empty() {
                        if let Err(err) = self.journal.compact(&[]) {
                            tracing::warn!(error = %err, "failed to compact profile journal");
                        }
                    }
                }
            }
            true
        }
    }

    fn finish(&mut self, final_state: ucc_contracts::WriteState) -> bool {
        self.finish_with_states(final_state, final_state, final_state)
    }
}

impl Drop for DurableProfileJournalGuard<'_> {
    fn drop(&mut self) {
        if self.in_flight_counted {
            self.in_flight_counted = false;
            let mut io_state = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
            io_state.0 = io_state.0.saturating_sub(1);
        }
        if self.inner.is_some() {
            // W2-R2 P1-2 / A1-RC-002: Do NOT synthesize `Compensated` on panic unwind;
            // dropping `self.inner` leaves the durable `NotStarted`/`Dispatched` intent
            // unresolved on disk so startup crash recovery detects the incomplete tx.
            warn!(
                tx_id = self.tx_id,
                "DurableProfileJournalGuard dropped unfinished (unwind); leaving intent unresolved"
            );
            self.facade.defer_journal_durability_unknown();
        }
    }
}

impl LiveUccdBackend {
    /// Injects a one-shot `ConfigError::DurabilityUncertain` right after `save_with_gate`
    /// replaces `settings.json` on the current thread (for UCC-23 integration tests).
    #[doc(hidden)]
    pub fn inject_next_settings_durability_uncertain_for_test(&self) {
        INJECT_NEXT_SETTINGS_DURABILITY_UNCERTAIN.with(|flag| flag.set(true));
    }

    pub(super) fn take_injected_settings_durability_uncertain(&self) -> bool {
        INJECT_NEXT_SETTINGS_DURABILITY_UNCERTAIN.with(|flag| flag.replace(false))
    }

    /// Calls `set_webcam_internal` and returns `(ok, wrote_hw)` where `wrote_hw` is `true`
    /// when `self.platform.set_webcam` was actually dispatched (even if it returned an error),
    /// ensuring rollback restores `prev_webcam` on partial hardware mutation (`P1-09`).
    fn set_webcam_tracked(&self, enabled: bool) -> (bool, bool) {
        let pre_seq = self.webcam_write_seq.load(Ordering::SeqCst);
        let ok = self.set_webcam_internal(enabled);
        let wrote_hw = self.webcam_write_seq.load(Ordering::SeqCst) != pre_seq;
        (ok, wrote_hw)
    }

    fn allocate_journal_tx_id(&self) -> Option<u64> {
        let mut cur = self.next_journal_tx_id.load(Ordering::Acquire);
        loop {
            let Some(next) = (cur != u64::MAX).then(|| cur.checked_add(1)).flatten() else {
                if !self.facade.is_profile_journal_blocked() {
                    self.facade.defer_journal_durability_unknown();
                }
                return None;
            };
            match self.next_journal_tx_id.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(cur),
                Err(actual) => cur = actual,
            }
        }
    }

    fn begin_durable_profile_journal_intent(
        &self,
        target_profile_id: &str,
    ) -> Option<DurableProfileJournalGuard<'_>> {
        self.begin_durable_profile_journal_intent_inner(target_profile_id, false)
    }

    fn begin_durable_profile_journal_intent_inner(
        &self,
        target_profile_id: &str,
        settings_only: bool,
    ) -> Option<DurableProfileJournalGuard<'_>> {
        let tx_id = self.allocate_journal_tx_id()?;
        let prev_profile_id = self.read_rw(&self.active_profile).id.clone();
        let expected_rev = self.facade.state_store().load().published_revision;
        let entries = if settings_only {
            vec![ucc_contracts::JournalEntry {
                op_id: ucc_contracts::OpId(1),
                resource: ucc_contracts::ResourceKey::new(JOURNAL_RES_SETTINGS),
                expected_resource_rev: expected_rev,
                baseline_value: ucc_contracts::ResourceValue::Text(prev_profile_id),
                target_value: ucc_contracts::ResourceValue::Text(target_profile_id.to_string()),
                state: ucc_contracts::WriteState::NotStarted,
            }]
        } else {
            vec![
                ucc_contracts::JournalEntry {
                    op_id: ucc_contracts::OpId(1),
                    resource: ucc_contracts::ResourceKey::new(JOURNAL_RES_ACTIVE),
                    expected_resource_rev: expected_rev,
                    baseline_value: ucc_contracts::ResourceValue::Text(prev_profile_id.clone()),
                    target_value: ucc_contracts::ResourceValue::Text(target_profile_id.to_string()),
                    state: ucc_contracts::WriteState::NotStarted,
                },
                ucc_contracts::JournalEntry {
                    op_id: ucc_contracts::OpId(2),
                    resource: ucc_contracts::ResourceKey::new(JOURNAL_RES_SETTINGS),
                    expected_resource_rev: expected_rev,
                    baseline_value: ucc_contracts::ResourceValue::Text(prev_profile_id.clone()),
                    target_value: ucc_contracts::ResourceValue::Text(target_profile_id.to_string()),
                    state: ucc_contracts::WriteState::NotStarted,
                },
                ucc_contracts::JournalEntry {
                    op_id: ucc_contracts::OpId(3),
                    resource: ucc_contracts::ResourceKey::new(JOURNAL_RES_FAN_DEVICE),
                    expected_resource_rev: expected_rev,
                    baseline_value: ucc_contracts::ResourceValue::Text(prev_profile_id),
                    target_value: ucc_contracts::ResourceValue::Text(target_profile_id.to_string()),
                    state: ucc_contracts::WriteState::NotStarted,
                },
            ]
        };
        let guard = {
            let mut io_state = self.lock_mutex(&self.tx_journal_io_lock);
            if !io_state.1 {
                if let Err(err) = self.ensure_tx_journal_parent_dir() {
                    let parent_display = self
                        .tx_journal
                        .path()
                        .parent()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default();
                    warn!(path = %parent_display, error = %err, "Cannot create TxJournal directory");
                    return None;
                }
                io_state.1 = true;
            }
            let guard = match ucc_daemon_core::JournalTransactionGuard::begin(
                self.tx_journal.as_ref(),
                tx_id,
                entries.clone(),
            ) {
                Ok(g) => g,
                Err(err) => {
                    io_state.1 = false;
                    warn!(tx_id, error = %err, "Durable TxJournal intent write failed");
                    return None;
                }
            };
            io_state.0 = io_state.0.saturating_add(1);
            guard
        };
        Some(DurableProfileJournalGuard {
            journal: self.tx_journal.as_ref(),
            io_lock: &self.tx_journal_io_lock,
            facade: self.facade.as_ref(),
            tx_id,
            entries,
            inner: Some(guard),
            in_flight_counted: true,
        })
    }
}
