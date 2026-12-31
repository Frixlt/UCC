// SPDX-License-Identifier: GPL-3.0-or-later
//! Profile transaction undo state, in-flight hardware baseline tracking, rollback, and commit reconciliation (`ISSUE-01`, `ISSUE-08`, `ISSUE-24`).

use super::{ApplyOutcome, LiveUccdBackend};
use std::sync::atomic::Ordering;
use tracing::warn;
use ucc_hardware::PlatformError;

/// Unified transactional undo log covering all hardware writes in `apply_profile_txn`.
#[derive(Default)]
pub(super) struct TxUndo {
    pub(super) cpu_rollback: Vec<(std::path::PathBuf, String)>,
    pub(super) hw_odm_prev: Option<i32>,
    pub(super) wrote_odm: bool,
    pub(super) prev_tdps: Vec<Option<i32>>,
    pub(super) tdps_written: usize,
    pub(super) prev_tcc_offset: Option<u8>,
    pub(super) wrote_tcc: bool,
    pub(super) prev_brightness: Option<i32>,
    pub(super) wrote_brightness: bool,
    pub(super) pre_brightness_direct_commit_seq: u64,
    pub(super) prev_webcam: Option<bool>,
    pub(super) wrote_webcam: bool,
    pub(super) pre_webcam_direct_commit_seq: u64,
    pub(super) charging_rb: Option<super::charging::ChargingRollback>,
    pub(super) prev_ctgp: Option<i32>,
    pub(super) wrote_ctgp: bool,
    pub(super) pre_ctgp_commit_seq: u64,
    pub(super) prev_dynamic_boost_w: Option<u8>,
    pub(super) wrote_dynamic_boost: bool,
    pub(super) prev_kb: Option<super::lighting_power::KeyboardRollbackSnapshot>,
    pub(super) wrote_kb: bool,
    pub(super) pre_kb_direct_commit_seq: u64,
}

impl LiveUccdBackend {
    pub(super) fn record_in_flight_tdp_baseline(&self, tx_id: u64, idx: usize, prev_w: i32) {
        let mut guard = self.lock_mutex(&self.in_flight_tdp_baselines);
        if !guard.iter().any(|(id, ch, _)| *id == tx_id && *ch == idx) {
            let effective = guard
                .iter()
                .filter(|(_, ch, _)| *ch == idx)
                .min_by_key(|(id, _, _)| *id)
                .map(|(_, _, w)| *w)
                .unwrap_or(prev_w);
            guard.push((tx_id, idx, effective));
        }
        self.tdp_write_seq.fetch_add(1, Ordering::SeqCst);
    }

    pub(super) fn record_in_flight_odm_baseline(&self, tx_id: u64, prev_code: i32) {
        let mut guard = self.lock_mutex(&self.in_flight_odm_baselines);
        if !guard.iter().any(|(id, _)| *id == tx_id) {
            let effective = guard
                .iter()
                .min_by_key(|(id, _)| *id)
                .map(|(_, v)| *v)
                .unwrap_or(prev_code);
            guard.push((tx_id, effective));
        }
        self.odm_write_seq.fetch_add(1, Ordering::SeqCst);
    }

    pub(super) fn read_pre_tx_odm_baseline(
        &self,
        tx_id: u64,
    ) -> Result<Option<i32>, PlatformError> {
        for _ in 0..4 {
            let seq_before = self.odm_write_seq.load(Ordering::SeqCst);
            if let Some(code) = self.lookup_other_in_flight_odm(tx_id) {
                return Ok(Some(code));
            }
            let live = match self.platform.read_perf_profile() {
                Ok(cur) => Ok(Some(cur)),
                Err(PlatformError::Unavailable) => Ok(None),
                Err(err) => Err(err),
            };
            if let Some(code) = self.lookup_other_in_flight_odm(tx_id) {
                return Ok(Some(code));
            }
            if self.odm_write_seq.load(Ordering::SeqCst) == seq_before {
                return live;
            }
        }
        if let Some(code) = self.lookup_other_in_flight_odm(tx_id) {
            return Ok(Some(code));
        }
        match self.platform.read_perf_profile() {
            Ok(cur) => Ok(Some(cur)),
            Err(PlatformError::Unavailable) => Ok(None),
            Err(err) => Err(err),
        }
    }

    pub(super) fn read_pre_tx_tdp_baseline(
        &self,
        tx_id: u64,
        idx: usize,
    ) -> Result<i32, PlatformError> {
        for _ in 0..4 {
            let seq_before = self.tdp_write_seq.load(Ordering::SeqCst);
            if let Some(w) = self.lookup_other_in_flight_tdp(tx_id, idx) {
                return Ok(w);
            }
            let live = self.platform.read_tdp(idx);
            if let Some(w) = self.lookup_other_in_flight_tdp(tx_id, idx) {
                return Ok(w);
            }
            if self.tdp_write_seq.load(Ordering::SeqCst) == seq_before {
                return live;
            }
        }
        if let Some(w) = self.lookup_other_in_flight_tdp(tx_id, idx) {
            return Ok(w);
        }
        self.platform.read_tdp(idx)
    }

    pub(super) fn lookup_other_in_flight_tdp(&self, tx_id: u64, idx: usize) -> Option<i32> {
        let guard = self.lock_mutex(&self.in_flight_tdp_baselines);
        guard
            .iter()
            .filter(|(id, ch, _)| *id != tx_id && *ch == idx)
            .min_by_key(|(id, _, _)| *id)
            .map(|(_, _, w)| *w)
    }

    pub(super) fn snapshot_unmanaged_tdp_baseline(&self, tx_id: u64, idx: usize) -> Option<i32> {
        for _ in 0..4 {
            let seq_before = self.tdp_write_seq.load(Ordering::SeqCst);
            if let Some(w) = self.lookup_other_in_flight_tdp(tx_id, idx) {
                return Some(w);
            }
            let live = self.platform.read_tdp(idx).ok();
            if let Some(w) = self.lookup_other_in_flight_tdp(tx_id, idx) {
                return Some(w);
            }
            if self.tdp_write_seq.load(Ordering::SeqCst) == seq_before {
                return live;
            }
        }
        self.lookup_other_in_flight_tdp(tx_id, idx)
            .or_else(|| self.platform.read_tdp(idx).ok())
    }

    pub(super) fn lookup_other_in_flight_odm(&self, tx_id: u64) -> Option<i32> {
        let guard = self.lock_mutex(&self.in_flight_odm_baselines);
        guard
            .iter()
            .filter(|(id, _)| *id != tx_id)
            .min_by_key(|(id, _)| *id)
            .map(|(_, c)| *c)
    }

    pub(super) fn snapshot_unmanaged_odm_baseline(&self, tx_id: u64) -> Option<i32> {
        for _ in 0..4 {
            let seq_before = self.odm_write_seq.load(Ordering::SeqCst);
            if let Some(code) = self.lookup_other_in_flight_odm(tx_id) {
                return Some(code);
            }
            let live = self.platform.read_perf_profile().ok();
            if let Some(code) = self.lookup_other_in_flight_odm(tx_id) {
                return Some(code);
            }
            if self.odm_write_seq.load(Ordering::SeqCst) == seq_before {
                return live;
            }
        }
        self.lookup_other_in_flight_odm(tx_id)
            .or_else(|| self.platform.read_perf_profile().ok())
    }

    pub(super) fn record_in_flight_ctgp_baseline(
        &self,
        tx_id: u64,
        prev_offset: i32,
        expected_commit_seq: u64,
    ) -> bool {
        let mut guard = self.lock_mutex(&self.in_flight_ctgp_baselines);
        if self.ctgp_commit_seq.load(Ordering::SeqCst) != expected_commit_seq {
            return false;
        }
        if !guard.iter().any(|(id, _)| *id == tx_id) {
            let effective = guard
                .iter()
                .min_by_key(|(id, _)| *id)
                .map(|(_, offset)| *offset)
                .unwrap_or(prev_offset);
            guard.push((tx_id, effective));
        }
        self.ctgp_write_seq.fetch_add(1, Ordering::SeqCst);
        true
    }

    pub(super) fn lookup_other_in_flight_ctgp(&self, tx_id: u64) -> Option<i32> {
        let guard = self.lock_mutex(&self.in_flight_ctgp_baselines);
        guard
            .iter()
            .filter(|(id, _)| *id != tx_id)
            .min_by_key(|(id, _)| *id)
            .map(|(_, offset)| *offset)
    }

    pub(super) fn snapshot_unmanaged_ctgp_baseline(&self, tx_id: u64) -> Option<i32> {
        for _ in 0..4 {
            let seq_before = self.ctgp_write_seq.load(Ordering::SeqCst);
            if let Some(offset) = self.lookup_other_in_flight_ctgp(tx_id) {
                return Some(offset);
            }
            let live = self.read_ctgp_baseline();
            if let Some(offset) = self.lookup_other_in_flight_ctgp(tx_id) {
                return Some(offset);
            }
            if self.ctgp_write_seq.load(Ordering::SeqCst) == seq_before {
                return live;
            }
        }
        self.lookup_other_in_flight_ctgp(tx_id)
            .or_else(|| self.read_ctgp_baseline())
    }

    pub(super) fn record_in_flight_kb_baseline(
        &self,
        tx_id: u64,
        prev_kb: &super::lighting_power::KeyboardRollbackSnapshot,
    ) {
        let mut guard = self.lock_mutex(&self.in_flight_kb_baselines);
        if !guard.iter().any(|(id, _)| *id == tx_id) {
            let effective = guard
                .iter()
                .min_by_key(|(id, _)| *id)
                .map(|(_, snap)| snap.clone())
                .unwrap_or_else(|| prev_kb.clone());
            guard.push((tx_id, effective));
        }
        self.kb_write_seq.fetch_add(1, Ordering::SeqCst);
    }

    pub(super) fn lookup_other_in_flight_kb(
        &self,
        tx_id: u64,
    ) -> Option<super::lighting_power::KeyboardRollbackSnapshot> {
        let guard = self.lock_mutex(&self.in_flight_kb_baselines);
        guard
            .iter()
            .filter(|(id, _)| *id != tx_id)
            .min_by_key(|(id, _)| *id)
            .map(|(_, snap)| snap.clone())
    }

    pub(super) fn snapshot_unmanaged_kb_baseline(
        &self,
        tx_id: u64,
    ) -> Option<super::lighting_power::KeyboardRollbackSnapshot> {
        for _ in 0..4 {
            let seq_before = self.kb_write_seq.load(Ordering::SeqCst);
            if let Some(snap) = self.lookup_other_in_flight_kb(tx_id) {
                return Some(snap);
            }
            let live = self.snapshot_keyboard_rollback();
            if let Some(snap) = self.lookup_other_in_flight_kb(tx_id) {
                return Some(snap);
            }
            if self.kb_write_seq.load(Ordering::SeqCst) == seq_before {
                return live;
            }
        }
        self.lookup_other_in_flight_kb(tx_id)
            .or_else(|| self.snapshot_keyboard_rollback())
    }

    pub(super) fn write_tdp_verified(&self, idx: usize, target_w: i32) -> bool {
        self.tdp_write_seq.fetch_add(1, Ordering::SeqCst);
        let res = self.platform.set_tdp(idx, target_w);
        self.tdp_write_seq.fetch_add(1, Ordering::SeqCst);
        res.is_ok()
            && !self.cooler_suspending.load(Ordering::SeqCst)
            && !self.is_ec_poisoned()
            && matches!(self.platform.read_tdp(idx), Ok(actual) if actual == target_w)
    }

    /// Reads current NVIDIA Dynamic Boost wattage via platform backend when supported.
    pub(super) fn read_platform_dynamic_boost(&self) -> Result<u8, PlatformError> {
        let watts = self.platform.read_dynamic_boost_watts()?;
        u8::try_from(watts).map_err(|_| {
            PlatformError::InvalidArgument("NVIDIA Dynamic Boost wattage out of range")
        })
    }

    pub(super) fn record_in_flight_tcc_baseline(&self, tx_id: u64, baseline: u8) {
        let mut inflight = self.lock_mutex(&self.in_flight_tcc_baselines);
        if !inflight.iter().any(|(id, _)| *id == tx_id) {
            let effective = inflight
                .iter()
                .min_by_key(|(id, _)| *id)
                .map(|(_, v)| *v)
                .unwrap_or(baseline);
            inflight.push((tx_id, effective));
        }
        self.tcc_write_seq.fetch_add(1, Ordering::SeqCst);
    }

    pub(super) fn lookup_other_in_flight_tcc(&self, tx_id: u64) -> Option<u8> {
        self.lock_mutex(&self.in_flight_tcc_baselines)
            .iter()
            .filter(|(id, _)| *id != tx_id)
            .min_by_key(|(id, _)| *id)
            .map(|(_, v)| *v)
    }

    pub(super) fn snapshot_unmanaged_tcc_baseline(&self, tx_id: u64) -> Option<u8> {
        for _ in 0..4 {
            let seq_before = self.tcc_write_seq.load(Ordering::SeqCst);
            if let Some(v) = self.lookup_other_in_flight_tcc(tx_id) {
                return Some(v);
            }
            let live = self.platform.read_tcc_offset().ok();
            if let Some(v) = self.lookup_other_in_flight_tcc(tx_id) {
                return Some(v);
            }
            if self.tcc_write_seq.load(Ordering::SeqCst) == seq_before {
                return live;
            }
        }
        self.lookup_other_in_flight_tcc(tx_id)
            .or_else(|| self.platform.read_tcc_offset().ok())
    }

    pub(super) fn record_in_flight_brightness_baseline(
        &self,
        tx_id: u64,
        baseline: i32,
        expected_direct_commit_seq: u64,
    ) -> bool {
        let mut inflight = self.lock_mutex(&self.in_flight_brightness_baselines);
        if self.brightness_direct_commit_seq.load(Ordering::SeqCst) != expected_direct_commit_seq {
            return false;
        }
        if !inflight.iter().any(|(id, _)| *id == tx_id) {
            let effective = inflight
                .iter()
                .min_by_key(|(id, _)| *id)
                .map(|(_, v)| *v)
                .unwrap_or(baseline);
            inflight.push((tx_id, effective));
        }
        self.brightness_write_seq.fetch_add(1, Ordering::SeqCst);
        true
    }

    pub(super) fn lookup_other_in_flight_brightness(&self, tx_id: u64) -> Option<i32> {
        self.lock_mutex(&self.in_flight_brightness_baselines)
            .iter()
            .filter(|(id, _)| *id != tx_id)
            .min_by_key(|(id, _)| *id)
            .map(|(_, v)| *v)
    }

    pub(super) fn snapshot_unmanaged_brightness_baseline(&self, tx_id: u64) -> Option<i32> {
        for _ in 0..4 {
            let seq_before = self.brightness_write_seq.load(Ordering::SeqCst);
            if let Some(v) = self.lookup_other_in_flight_brightness(tx_id) {
                return Some(v);
            }
            let live = Some(self.get_display_brightness_impl()).filter(|&b| b >= 0);
            if let Some(v) = self.lookup_other_in_flight_brightness(tx_id) {
                return Some(v);
            }
            if self.brightness_write_seq.load(Ordering::SeqCst) == seq_before {
                return live;
            }
        }
        self.lookup_other_in_flight_brightness(tx_id)
            .or_else(|| Some(self.get_display_brightness_impl()).filter(|&b| b >= 0))
    }

    pub(super) fn record_in_flight_webcam_baseline(
        &self,
        tx_id: u64,
        baseline: bool,
        expected_direct_commit_seq: u64,
    ) -> bool {
        let mut inflight = self.lock_mutex(&self.in_flight_webcam_baselines);
        if self.webcam_direct_commit_seq.load(Ordering::SeqCst) != expected_direct_commit_seq {
            return false;
        }
        if !inflight.iter().any(|(id, _)| *id == tx_id) {
            let effective = inflight
                .iter()
                .min_by_key(|(id, _)| *id)
                .map(|(_, v)| *v)
                .unwrap_or(baseline);
            inflight.push((tx_id, effective));
        }
        self.webcam_write_seq.fetch_add(1, Ordering::SeqCst);
        true
    }

    pub(super) fn lookup_other_in_flight_webcam(&self, tx_id: u64) -> Option<bool> {
        self.lock_mutex(&self.in_flight_webcam_baselines)
            .iter()
            .filter(|(id, _)| *id != tx_id)
            .min_by_key(|(id, _)| *id)
            .map(|(_, v)| *v)
    }

    pub(super) fn snapshot_unmanaged_webcam_baseline(&self, tx_id: u64) -> Option<bool> {
        for _ in 0..4 {
            let seq_before = self.webcam_write_seq.load(Ordering::SeqCst);
            if let Some(v) = self.lookup_other_in_flight_webcam(tx_id) {
                return Some(v);
            }
            let live = self
                .webcam_sw_available_impl()
                .then(|| self.platform.read_webcam().ok())
                .flatten();
            if let Some(v) = self.lookup_other_in_flight_webcam(tx_id) {
                return Some(v);
            }
            if self.webcam_write_seq.load(Ordering::SeqCst) == seq_before {
                return live;
            }
        }
        self.lookup_other_in_flight_webcam(tx_id).or_else(|| {
            self.webcam_sw_available_impl()
                .then(|| self.platform.read_webcam().ok())
                .flatten()
        })
    }

    pub(super) fn record_in_flight_dynamic_boost_baseline(&self, tx_id: u64, baseline: u8) {
        let mut inflight = self.lock_mutex(&self.in_flight_dynamic_boost_baselines);
        if !inflight.iter().any(|(id, _)| *id == tx_id) {
            let effective = inflight
                .iter()
                .min_by_key(|(id, _)| *id)
                .map(|(_, v)| *v)
                .unwrap_or(baseline);
            inflight.push((tx_id, effective));
        }
        self.dynamic_boost_write_seq.fetch_add(1, Ordering::SeqCst);
    }

    pub(super) fn lookup_other_in_flight_dynamic_boost(&self, tx_id: u64) -> Option<u8> {
        self.lock_mutex(&self.in_flight_dynamic_boost_baselines)
            .iter()
            .filter(|(id, _)| *id != tx_id)
            .min_by_key(|(id, _)| *id)
            .map(|(_, v)| *v)
    }

    pub(super) fn snapshot_unmanaged_dynamic_boost_baseline(&self, tx_id: u64) -> Option<u8> {
        for _ in 0..4 {
            let seq_before = self.dynamic_boost_write_seq.load(Ordering::SeqCst);
            if let Some(v) = self.lookup_other_in_flight_dynamic_boost(tx_id) {
                return Some(v);
            }
            let live = self.read_platform_dynamic_boost().ok();
            if let Some(v) = self.lookup_other_in_flight_dynamic_boost(tx_id) {
                return Some(v);
            }
            if self.dynamic_boost_write_seq.load(Ordering::SeqCst) == seq_before {
                return live;
            }
        }
        self.lookup_other_in_flight_dynamic_boost(tx_id)
            .or_else(|| self.read_platform_dynamic_boost().ok())
    }

    /// Applies CPU TCC offset while advancing `tcc_write_seq` for Phase 3 dirty detection.
    pub(super) fn set_tcc_offset_tracked(&self, offset: u8) -> Result<(), PlatformError> {
        self.tcc_write_seq.fetch_add(1, Ordering::SeqCst);
        let res = self.platform.set_tcc_offset(offset);
        self.tcc_write_seq.fetch_add(1, Ordering::SeqCst);
        res
    }

    /// Applies NVIDIA Dynamic Boost wattage (`0..=25` W) via platform backend when supported.
    pub(super) fn apply_platform_dynamic_boost(&self, watts: u8) -> Result<(), PlatformError> {
        if watts > 25 {
            return Err(PlatformError::InvalidArgument(
                "NVIDIA Dynamic Boost must be 0..=25 W",
            ));
        }
        self.dynamic_boost_write_seq.fetch_add(1, Ordering::SeqCst);
        let res = self.platform.set_dynamic_boost_watts(i32::from(watts));
        self.dynamic_boost_write_seq.fetch_add(1, Ordering::SeqCst);
        res
    }

    pub(super) fn rollback_aborted(&self) -> bool {
        if self.shutdown_wait_expired.load(Ordering::SeqCst)
            || self.cooler_suspending.load(Ordering::SeqCst)
            || self.is_ec_poisoned()
            || self.facade.arbiter().p0_latch_active()
            || matches!(
                self.facade.arbiter().ownership(),
                ucc_contracts::OwnershipState::Fenced(_)
                    | ucc_contracts::OwnershipState::Revoking(_)
            )
        {
            return true;
        }
        matches!(
            self.facade.state_store().load().observed.lifecycle,
            ucc_contracts::LifecycleState::Suspending
                | ucc_contracts::LifecycleState::Suspended
                | ucc_contracts::LifecycleState::ShuttingDown
                | ucc_contracts::LifecycleState::Stopped
        )
    }

    pub(super) fn defer_facade_partial_degraded(&self) {
        let epoch = self.profile_commit_epoch.load(Ordering::SeqCst);
        let mut cur = self
            .pending_facade_partial_degraded_epoch
            .load(Ordering::SeqCst);
        loop {
            if self.profile_commit_epoch.load(Ordering::SeqCst) != epoch {
                return;
            }
            if cur != u64::MAX && cur >= epoch {
                return;
            }
            match self.pending_facade_partial_degraded_epoch.compare_exchange(
                cur,
                epoch,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return,
                Err(next) => cur = next,
            }
        }
    }

    /// Flushes any deferred `PartialDegraded` `StateStore` commit recorded while holding
    /// `hw_reconcile_lock` (`W7-04`, `W8-02`). Must only be called when `hw_reconcile_lock` is NOT held.
    pub(super) fn flush_pending_facade_partial_degraded(&self) {
        let _flush_guard = self.lock_mutex(&self.facade_partial_degraded_flush_lock);
        let pending_epoch = self
            .pending_facade_partial_degraded_epoch
            .load(Ordering::SeqCst);
        if pending_epoch == u64::MAX {
            return;
        }
        if self.profile_commit_epoch.load(Ordering::SeqCst) == pending_epoch {
            let _ = self
                .facade
                .state_store()
                .try_commit_transition_result(None, |st| {
                    if self.profile_commit_epoch.load(Ordering::SeqCst) != pending_epoch {
                        return Err(());
                    }
                    let mut changed = false;
                    if !st.applied.mode_reapply_pending {
                        st.applied.mode_reapply_pending = true;
                        changed = true;
                    }
                    if !matches!(
                        *st.transition_status,
                        ucc_daemon_core::TransitionStatus::Unknown
                            | ucc_daemon_core::TransitionStatus::PartialDegraded
                    ) {
                        *st.transition_status = ucc_daemon_core::TransitionStatus::PartialDegraded;
                        changed = true;
                    }
                    if changed {
                        Ok(())
                    } else {
                        Err(())
                    }
                });
        }
        let _ = self.pending_facade_partial_degraded_epoch.compare_exchange(
            pending_epoch,
            u64::MAX,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
    }

    /// Marks rollback state dirty while `hw_reconcile_lock` is held, deferring the `StateStore`
    /// update until the caller invokes [`Self::flush_pending_facade_partial_degraded`] (`W7-04`).
    pub(super) fn mark_rollback_dirty_if_live_abort_locked(&self) {
        if !self.shutdown_wait_expired.load(Ordering::SeqCst) {
            *self.lock_mutex(&self.last_applied_profile_state) = None;
            *self.lock_mutex(&self.cpu_policy_applied_rev) = None;
            self.set_mode_reapply_pending(true);
            self.defer_facade_partial_degraded();
        }
    }

    pub(super) fn mark_rollback_dirty_if_live_abort(&self) {
        self.mark_rollback_dirty_if_live_abort_locked();
        self.flush_pending_facade_partial_degraded();
    }

    pub(super) fn restore_device_writes(
        &self,
        prev_brightness: Option<i32>,
        wrote_brightness: bool,
        prev_webcam: Option<bool>,
        wrote_webcam: bool,
        start_epoch: Option<u64>,
    ) -> bool {
        let superseded =
            || start_epoch.is_some_and(|e| self.profile_commit_epoch.load(Ordering::SeqCst) != e);
        let mut ok = true;
        if wrote_webcam {
            if self.rollback_aborted() || superseded() {
                return false;
            }
            if let Some(prev) = prev_webcam {
                if !self.set_webcam_internal_checked(prev, true) {
                    warn!(prev, "Failed restoring webcam state during rollback");
                    ok = false;
                }
            } else {
                warn!("Webcam rollback skipped: no baseline captured");
                ok = false;
            }
        }
        if wrote_brightness {
            if self.rollback_aborted() || superseded() {
                return false;
            }
            if let Some(prev) = prev_brightness {
                if !self.set_display_brightness_internal_checked(prev, true) {
                    warn!(prev, "Failed restoring display brightness during rollback");
                    ok = false;
                }
            } else {
                warn!("Brightness rollback skipped: no baseline captured");
                ok = false;
            }
        }
        ok
    }

    /// Rolls back all hardware mutations recorded in `TxUndo` while holding `hw_reconcile_lock`.
    #[must_use]
    pub(super) fn rollback_tx(&self, mut undo: TxUndo, start_epoch: Option<u64>) -> bool {
        let guard = self.lock_mutex(&self.hw_reconcile_lock);
        let ok = self.rollback_tx_locked(&mut undo, start_epoch, &guard);
        drop(guard);
        self.flush_pending_facade_partial_degraded();
        ok
    }

    #[must_use]
    pub(super) fn rollback_tx_locked(
        &self,
        undo: &mut TxUndo,
        start_epoch: Option<u64>,
        guard: &std::sync::MutexGuard<'_, ()>,
    ) -> bool {
        let superseded =
            || start_epoch.is_some_and(|e| self.profile_commit_epoch.load(Ordering::SeqCst) != e);
        if superseded() {
            if matches!(
                self.reconcile_to_latest_committed_inner(undo, guard, true),
                ApplyOutcome::Failed
            ) {
                warn!("Superseded rollback reconciliation to latest committed profile failed");
                return false;
            }
            return true;
        }

        let mut ok = true;
        // 1. Keyboard
        if undo.wrote_kb {
            if self.rollback_aborted() {
                self.mark_rollback_dirty_if_live_abort_locked();
                return false;
            }
            let direct_kb_committed =
                self.kb_direct_commit_seq.load(Ordering::SeqCst) != undo.pre_kb_direct_commit_seq;
            let target_kb = if direct_kb_committed {
                self.lock_mutex(&self.latest_committed_profile)
                    .as_ref()
                    .and_then(|r| r.hw_kb.clone())
                    .or_else(|| self.lock_mutex(&self.last_direct_kb_snapshot).clone())
            } else {
                undo.prev_kb.clone()
            };
            if let Some(ref snap) = target_kb {
                if !self.restore_keyboard_rollback(snap, start_epoch) {
                    warn!("Failed restoring keyboard state during rollback");
                    ok = false;
                }
            } else {
                warn!("Keyboard rollback skipped: no baseline captured");
                ok = false;
            }
        }
        // 2. NVIDIA Dynamic Boost
        if undo.wrote_dynamic_boost {
            if self.rollback_aborted() {
                self.mark_rollback_dirty_if_live_abort_locked();
                return false;
            }
            if let Some(prev_db) = undo.prev_dynamic_boost_w {
                match self.apply_platform_dynamic_boost(prev_db) {
                    Ok(()) | Err(PlatformError::Unsupported(_)) => {}
                    Err(err) => {
                        warn!(
                            prev_db,
                            error = %err,
                            "Failed restoring NVIDIA Dynamic Boost during rollback"
                        );
                        ok = false;
                    }
                }
            } else {
                warn!("Dynamic Boost rollback skipped: no baseline captured");
                ok = false;
            }
        }
        // 3. cTGP
        if undo.wrote_ctgp {
            if self.rollback_aborted() {
                self.mark_rollback_dirty_if_live_abort_locked();
                return false;
            }
            let target_ctgp =
                if self.ctgp_commit_seq.load(Ordering::SeqCst) != undo.pre_ctgp_commit_seq {
                    self.lock_mutex(&self.latest_committed_profile)
                        .as_ref()
                        .and_then(|r| r.hw_ctgp)
                        .or_else(|| *self.lock_mutex(&self.last_direct_ctgp_offset))
                        .or(undo.prev_ctgp)
                } else {
                    undo.prev_ctgp
                };
            if !self.restore_ctgp_baseline(target_ctgp, start_epoch) {
                warn!("Failed restoring cTGP baseline during rollback");
                ok = false;
            }
        }
        // 4. Charging
        if let Some(ref rb) = undo.charging_rb {
            if self.rollback_aborted() {
                self.mark_rollback_dirty_if_live_abort_locked();
                return false;
            }
            if !self.restore_charging_rollback(rb, start_epoch) {
                warn!("Failed restoring charging settings during rollback");
                ok = false;
            }
        }
        // 5. Webcam & Display brightness
        let direct_webcam_committed = self.webcam_direct_commit_seq.load(Ordering::SeqCst)
            != undo.pre_webcam_direct_commit_seq;
        let target_webcam = if direct_webcam_committed {
            self.lock_mutex(&self.latest_committed_profile)
                .as_ref()
                .and_then(|r| r.hw_webcam)
                .or_else(|| *self.lock_mutex(&self.last_direct_webcam))
        } else {
            undo.prev_webcam
        };
        let direct_brightness_committed = self.brightness_direct_commit_seq.load(Ordering::SeqCst)
            != undo.pre_brightness_direct_commit_seq;
        let target_brightness = if direct_brightness_committed {
            self.lock_mutex(&self.latest_committed_profile)
                .as_ref()
                .and_then(|r| r.hw_brightness)
                .or_else(|| *self.lock_mutex(&self.last_direct_brightness))
        } else {
            undo.prev_brightness
        };
        if !self.restore_device_writes(
            target_brightness,
            undo.wrote_brightness,
            target_webcam,
            undo.wrote_webcam,
            start_epoch,
        ) {
            if superseded() {
                if matches!(
                    self.reconcile_to_latest_committed_inner(undo, guard, true),
                    ApplyOutcome::Failed
                ) {
                    warn!("Superseded rollback reconciliation to latest committed profile failed");
                    return false;
                }
                return true;
            }
            ok = false;
        }
        // 6. CPU TCC offset
        if undo.wrote_tcc {
            if self.rollback_aborted() {
                self.mark_rollback_dirty_if_live_abort_locked();
                return false;
            }
            if let Some(prev_tcc) = undo.prev_tcc_offset {
                match self.set_tcc_offset_tracked(prev_tcc) {
                    Ok(()) | Err(PlatformError::Unsupported(_)) => {}
                    Err(err) => {
                        warn!(
                            prev_tcc,
                            error = %err,
                            "Failed restoring CPU TCC offset during rollback"
                        );
                        ok = false;
                    }
                }
            } else {
                warn!("CPU TCC offset rollback skipped: no baseline captured");
                ok = false;
            }
        }
        // 7. ODM performance profile
        let tdp_count = if undo.wrote_odm {
            undo.prev_tdps.len()
        } else {
            undo.tdps_written.min(undo.prev_tdps.len())
        };
        if undo.wrote_odm {
            if self.rollback_aborted() {
                self.mark_rollback_dirty_if_live_abort_locked();
                return false;
            }
            if let Some(code) = undo.hw_odm_prev {
                self.odm_write_seq.fetch_add(1, Ordering::SeqCst);
                let res = self.platform.set_perf_profile(code);
                self.odm_write_seq.fetch_add(1, Ordering::SeqCst);
                if let Err(err) = res {
                    warn!(code, error = %err, "ODM rollback set_perf_profile failed");
                    ok = false;
                } else if self.cooler_suspending.load(Ordering::SeqCst) || self.is_ec_poisoned() {
                    warn!(code, "ODM rollback interrupted by suspend or EC poison");
                    ok = false;
                } else {
                    match self.platform.read_perf_profile() {
                        Ok(actual) if actual == code => {}
                        Err(PlatformError::Unsupported(_)) => {}
                        other => {
                            warn!(code, ?other, "ODM rollback readback mismatch");
                            ok = false;
                        }
                    }
                }
            } else {
                match self.platform.read_perf_profile() {
                    Err(PlatformError::Unsupported(_) | PlatformError::Unavailable) => {
                        warn!(
                            "ODM profile rollback skipped: platform cannot report prior ODM profile baseline"
                        );
                    }
                    _ => {
                        warn!("ODM profile rollback skipped: no baseline captured");
                        ok = false;
                    }
                }
            }
        }
        // 8. TDPs (reverse channel order)
        for rb_idx in (0..tdp_count).rev() {
            if self.rollback_aborted() {
                self.mark_rollback_dirty_if_live_abort_locked();
                return false;
            }
            let Some(prev_w) = undo.prev_tdps.get(rb_idx).copied().flatten() else {
                warn!(
                    channel = rb_idx,
                    "TDP channel rollback skipped: no baseline captured"
                );
                ok = false;
                continue;
            };
            self.tdp_write_seq.fetch_add(1, Ordering::SeqCst);
            let set_res = self.platform.set_tdp(rb_idx, prev_w);
            self.tdp_write_seq.fetch_add(1, Ordering::SeqCst);
            if let Err(ref err) = set_res {
                warn!(
                    channel = rb_idx,
                    prev_w,
                    error = %err,
                    "Failed restoring TDP channel during rollback"
                );
                ok = false;
            } else if self.cooler_suspending.load(Ordering::SeqCst) || self.is_ec_poisoned() {
                ok = false;
            } else {
                match self.platform.read_tdp(rb_idx) {
                    Ok(actual) if actual == prev_w => {}
                    other => {
                        warn!(
                            channel = rb_idx,
                            prev_w,
                            readback = ?other,
                            "TDP channel readback mismatch during rollback"
                        );
                        ok = false;
                    }
                }
            }
        }
        // 9. CPU sysfs writes
        if self.rollback_aborted() {
            self.mark_rollback_dirty_if_live_abort_locked();
            return false;
        }
        let cpu_rb = std::mem::take(&mut undo.cpu_rollback);
        if !self.rollback_cpu_writes(cpu_rb) {
            ok = false;
        }
        if self.rollback_aborted() {
            self.mark_rollback_dirty_if_live_abort_locked();
            return false;
        }
        if !ok {
            warn!("Hardware rollback incomplete; syncing active profile from confirmed hardware readback");
            self.sync_active_profile_from_hw_readback();
            *self.lock_mutex(&self.last_applied_profile_state) = None;
            *self.lock_mutex(&self.cpu_policy_applied_rev) = None;
            self.set_mode_reapply_pending(true);
            self.defer_facade_partial_degraded();
        }
        ok
    }

    pub(super) fn abort_apply_on_shutdown(
        &self,
        mut undo: TxUndo,
        start_epoch: u64,
        rollback_failed: &mut bool,
    ) -> ApplyOutcome {
        if self.rollback_aborted() {
            self.mark_rollback_dirty_if_live_abort();
            *rollback_failed = true;
            return ApplyOutcome::Failed;
        }
        let guard = self.lock_mutex(&self.hw_reconcile_lock);
        let outcome =
            self.abort_apply_on_shutdown_locked(&mut undo, start_epoch, rollback_failed, &guard);
        drop(guard);
        self.flush_pending_facade_partial_degraded();
        outcome
    }

    pub(super) fn abort_apply_on_shutdown_locked(
        &self,
        undo: &mut TxUndo,
        start_epoch: u64,
        rollback_failed: &mut bool,
        guard: &std::sync::MutexGuard<'_, ()>,
    ) -> ApplyOutcome {
        if self.rollback_aborted() {
            self.mark_rollback_dirty_if_live_abort_locked();
            *rollback_failed = true;
            return ApplyOutcome::Failed;
        }
        if !self.rollback_tx_locked(undo, Some(start_epoch), guard) {
            *rollback_failed = true;
            warn!("Shutdown rollback during profile apply was incomplete");
        }
        ApplyOutcome::Failed
    }

    fn reconcile_aborted(&self) -> bool {
        self.write_aborted_by_shutdown() || self.rollback_aborted()
    }

    fn abort_reconcile(&self) -> ApplyOutcome {
        if !self.write_aborted_by_shutdown() {
            *self.lock_mutex(&self.last_applied_profile_state) = None;
            *self.lock_mutex(&self.cpu_policy_applied_rev) = None;
            self.set_mode_reapply_pending(true);
            self.defer_facade_partial_degraded();
        }
        ApplyOutcome::Failed
    }

    pub(super) fn reconcile_to_latest_committed(&self, mut undo: TxUndo) -> ApplyOutcome {
        if self.rollback_aborted() {
            let outcome = self.abort_reconcile();
            self.flush_pending_facade_partial_degraded();
            return outcome;
        }
        let guard = self.lock_mutex(&self.hw_reconcile_lock);
        let outcome = self.reconcile_to_latest_committed_locked(&mut undo, &guard);
        drop(guard);
        self.flush_pending_facade_partial_degraded();
        outcome
    }

    pub(super) fn reconcile_to_latest_committed_locked(
        &self,
        undo: &mut TxUndo,
        guard: &std::sync::MutexGuard<'_, ()>,
    ) -> ApplyOutcome {
        self.reconcile_to_latest_committed_inner(undo, guard, true)
    }

    fn reconcile_to_latest_committed_inner(
        &self,
        undo: &mut TxUndo,
        _guard: &std::sync::MutexGuard<'_, ()>,
        allow_during_shutdown_rollback: bool,
    ) -> ApplyOutcome {
        let aborted = || {
            if allow_during_shutdown_rollback {
                self.rollback_aborted()
            } else {
                self.reconcile_aborted()
            }
        };
        if aborted() {
            return self.abort_reconcile();
        }
        let latest = self.lock_mutex(&self.latest_committed_profile).clone();
        let Some(latest) = latest else {
            warn!("reconcile_to_latest_committed failed: no committed profile");
            return ApplyOutcome::Failed;
        };
        fn fail_repair(repair_ok: &mut bool, reason: &str) {
            warn!(reason, "reconcile_to_latest_committed repair failure");
            *repair_ok = false;
        }
        let mut repair_ok = true;
        let raw_cpu_rb = std::mem::take(&mut undo.cpu_rollback);
        let latest_manages_freq = latest.profile.cpu.min_freq_khz.is_some()
            || latest.profile.cpu.max_freq_khz.is_some()
            || latest.profile.cpu.min_freq_sentinel.is_some()
            || latest.profile.cpu.max_freq_sentinel.is_some();
        let onlining_dirs: std::collections::HashSet<std::path::PathBuf> = raw_cpu_rb
            .iter()
            .filter_map(|(p, prev)| {
                (p.file_name().and_then(|n| n.to_str()) == Some("online") && prev.trim() == "1")
                    .then(|| p.parent().map(|d| d.to_path_buf()))
                    .flatten()
            })
            .collect();
        if self.is_domain_poisoned(ucc_daemon_core::HardwareDomain::SysfsCpu) {
            if !raw_cpu_rb.is_empty() {
                warn!("SysfsCpu domain poisoned; skipping CPU rollback during reconcile");
                repair_ok = false;
            }
        } else {
            let cpu_rb: Vec<(std::path::PathBuf, String)> = raw_cpu_rb
                .into_iter()
                .filter(|(p, _)| {
                    let fname = p.file_name().and_then(|n| n.to_str());
                    if latest_manages_freq
                        && matches!(fname, Some("scaling_min_freq" | "scaling_max_freq"))
                    {
                        return false;
                    }
                    if let Some(cpufreq_dir) = p.parent() {
                        if cpufreq_dir.file_name().and_then(|n| n.to_str()) == Some("cpufreq") {
                            if let Some(cpu_dir) = cpufreq_dir.parent() {
                                if !onlining_dirs.contains(cpu_dir)
                                    && self
                                        .sysfs
                                        .read(&cpu_dir.join("online"))
                                        .ok()
                                        .is_some_and(|v| v.trim() == "0")
                                {
                                    return false;
                                }
                            }
                        }
                    }
                    true
                })
                .collect();
            if !self.rollback_cpu_writes(cpu_rb) {
                fail_repair(&mut repair_ok, "cpu_rollback_failed");
            }
        }
        if aborted() {
            return self.abort_reconcile();
        }
        if self
            .apply_cpu_settings_for_reconcile(&latest.profile, allow_during_shutdown_rollback)
            .is_err()
        {
            fail_repair(&mut repair_ok, "cpu_apply_failed");
        }
        if aborted() {
            return self.abort_reconcile();
        }

        // Reconcile ODM profile BEFORE restoring/applying TDP channels, because EC
        // `set_perf_profile()` resets TDP channels to ODM firmware defaults.
        let mut wrote_odm_here = false;
        let odm_target = if let Some(ref odm_name) = latest.profile.odm_profile_name {
            if self.platform.is_available() && self.capabilities.perf_profiles_available > 0 {
                self.resolve_odm_profile_code(odm_name).or_else(|| {
                    fail_repair(&mut repair_ok, "odm_unknown_profile_code");
                    None
                })
            } else {
                None
            }
        } else if undo.wrote_odm {
            latest.hw_odm.or(undo.hw_odm_prev).or_else(|| {
                fail_repair(&mut repair_ok, "odm_missing_baseline");
                None
            })
        } else {
            None
        };
        if let Some(code) = odm_target {
            self.odm_write_seq.fetch_add(1, Ordering::SeqCst);
            let res = self.platform.set_perf_profile(code);
            self.odm_write_seq.fetch_add(1, Ordering::SeqCst);
            if res.is_err() {
                fail_repair(&mut repair_ok, "odm_set_failed");
            } else {
                wrote_odm_here = true;
                if self.cooler_suspending.load(Ordering::SeqCst) || self.is_ec_poisoned() {
                    fail_repair(&mut repair_ok, "odm_suspend_or_poison");
                } else {
                    match self.platform.read_perf_profile() {
                        Ok(actual) if actual == code => {}
                        Err(PlatformError::Unsupported(_)) => {}
                        _ => fail_repair(&mut repair_ok, "odm_readback_mismatch"),
                    }
                }
            }
        }
        if aborted() {
            return self.abort_reconcile();
        }
        let undo_tdp_count = if undo.wrote_odm {
            undo.prev_tdps.len()
        } else {
            undo.tdps_written.min(undo.prev_tdps.len())
        };
        if self.platform.is_available() && self.capabilities.tdp_channels > 0 {
            for (idx, &watts) in latest.profile.odm_power_limits.iter().enumerate() {
                if aborted() {
                    return self.abort_reconcile();
                }
                let Ok(w_i32) = i32::try_from(watts) else {
                    fail_repair(&mut repair_ok, "tdp_range_overflow");
                    continue;
                };
                if !self.write_tdp_verified(idx, w_i32) {
                    fail_repair(&mut repair_ok, "tdp_write_failed");
                }
            }

            let wrote_odm_for_latest_profile =
                latest.profile.odm_profile_name.is_some() && wrote_odm_here;
            let unmanaged_tdp_count = if wrote_odm_here {
                self.capabilities.tdp_channels.max(undo_tdp_count)
            } else {
                undo_tdp_count
            };
            for idx in latest.profile.odm_power_limits.len()..unmanaged_tdp_count {
                if aborted() {
                    return self.abort_reconcile();
                }
                let expected = latest.hw_tdps.get(idx).copied().flatten().or_else(|| {
                    if wrote_odm_for_latest_profile {
                        None
                    } else {
                        undo.prev_tdps.get(idx).copied().flatten()
                    }
                });
                match expected {
                    Some(w) => {
                        if !self.write_tdp_verified(idx, w) {
                            fail_repair(&mut repair_ok, "tdp_restore_failed");
                        }
                    }
                    None if idx < undo_tdp_count && !wrote_odm_for_latest_profile => {
                        fail_repair(&mut repair_ok, "tdp_missing_baseline");
                    }
                    None => {}
                }
            }
        }

        if aborted() {
            return self.abort_reconcile();
        }

        // Reconcile TCC offset
        if self.platform.is_available() {
            if let Some(max_temp_c) = latest.profile.cpu.max_temp_c {
                if (80..=105).contains(&max_temp_c) {
                    let offset = 105u8.saturating_sub(max_temp_c);
                    match self.set_tcc_offset_tracked(offset) {
                        Ok(()) | Err(PlatformError::Unsupported(_)) => {}
                        Err(err) => {
                            warn!(offset, error = %err, "reconcile: set_tcc_offset failed");
                            repair_ok = false;
                        }
                    }
                } else {
                    fail_repair(&mut repair_ok, "tcc_max_temp_out_of_range");
                }
            } else if undo.wrote_tcc {
                if let Some(prev_tcc) = latest.hw_tcc.or(undo.prev_tcc_offset) {
                    match self.set_tcc_offset_tracked(prev_tcc) {
                        Ok(()) | Err(PlatformError::Unsupported(_)) => {}
                        Err(err) => {
                            warn!(prev_tcc, error = %err, "reconcile: restore tcc_offset failed");
                            repair_ok = false;
                        }
                    }
                } else {
                    fail_repair(&mut repair_ok, "tcc_missing_baseline");
                }
            }
        }

        if aborted() {
            return self.abort_reconcile();
        }

        // Reconcile display brightness & webcam if overwritten and unmanaged by latest
        if undo.wrote_webcam && !latest.profile.webcam.use_status {
            let direct_webcam_committed = self.webcam_direct_commit_seq.load(Ordering::SeqCst)
                != undo.pre_webcam_direct_commit_seq;
            let target_webcam = if direct_webcam_committed {
                latest
                    .hw_webcam
                    .or_else(|| *self.lock_mutex(&self.last_direct_webcam))
            } else {
                latest.hw_webcam.or(undo.prev_webcam)
            };
            if let Some(prev) = target_webcam {
                if !self.set_webcam_internal_checked(prev, allow_during_shutdown_rollback) {
                    fail_repair(&mut repair_ok, "webcam_restore_failed");
                }
            } else {
                fail_repair(&mut repair_ok, "webcam_missing_baseline");
            }
        }
        if aborted() {
            return self.abort_reconcile();
        }
        if undo.wrote_brightness && !latest.profile.display.use_brightness {
            let direct_brightness_committed =
                self.brightness_direct_commit_seq.load(Ordering::SeqCst)
                    != undo.pre_brightness_direct_commit_seq;
            let target_brightness = if direct_brightness_committed {
                latest
                    .hw_brightness
                    .or_else(|| *self.lock_mutex(&self.last_direct_brightness))
            } else {
                latest.hw_brightness.or(undo.prev_brightness)
            };
            if let Some(prev) = target_brightness {
                if !self
                    .set_display_brightness_internal_checked(prev, allow_during_shutdown_rollback)
                {
                    fail_repair(&mut repair_ok, "brightness_restore_failed");
                }
            } else {
                fail_repair(&mut repair_ok, "brightness_missing_baseline");
            }
        }

        if aborted() {
            return self.abort_reconcile();
        }

        // Reconcile charging: always restore any charging fields dirtied by the aborted tx
        // before re-applying `latest.profile`, so unmanaged fields cannot leak on hardware
        // when `latest` manages a different subset of charging fields.
        if let Some(ref rb) = undo.charging_rb {
            if !self.restore_charging_rollback(rb, None) {
                fail_repair(&mut repair_ok, "charging_rollback_failed");
            }
        }
        if aborted() {
            return self.abort_reconcile();
        }
        let skip = {
            let committed = self.lock_mutex(&self.charging_commit_state);
            super::charging::ChargingSkipMask {
                start: committed.start_seq > latest.charging_op_seqs.start,
                end: committed.end_seq > latest.charging_op_seqs.end,
                charge_type: committed.charge_type_seq > latest.charging_op_seqs.charge_type,
                profile: committed.charging_profile_seq > latest.charging_op_seqs.profile,
                priority: committed.charging_priority_seq > latest.charging_op_seqs.priority,
            }
        };
        if self
            .apply_charging_settings_for_reconcile(
                &latest.profile,
                None,
                skip,
                allow_during_shutdown_rollback,
            )
            .is_err()
        {
            fail_repair(&mut repair_ok, "charging_apply_failed");
        }
        if aborted() {
            return self.abort_reconcile();
        }

        // Reconcile cTGP (no swallowed errors)
        if let Some(offset) = latest.profile.nvidia_ctgp_offset {
            if self.has_ctgp_controller()
                && self
                    .set_nvidia_power_offset_internal_checked(
                        offset,
                        allow_during_shutdown_rollback,
                    )
                    .is_none()
            {
                warn!(offset, "reconcile: set_nvidia_power_offset_internal failed");
                repair_ok = false;
            }
        } else if undo.wrote_ctgp {
            let target_ctgp =
                if self.ctgp_commit_seq.load(Ordering::SeqCst) != undo.pre_ctgp_commit_seq {
                    latest
                        .hw_ctgp
                        .or_else(|| *self.lock_mutex(&self.last_direct_ctgp_offset))
                        .or(undo.prev_ctgp)
                } else {
                    latest.hw_ctgp.or(undo.prev_ctgp)
                };
            if let Some(prev) = target_ctgp {
                if !self.restore_ctgp_baseline(Some(prev), None) {
                    warn!(prev, "reconcile: restore_ctgp_baseline failed");
                    repair_ok = false;
                }
            } else {
                fail_repair(&mut repair_ok, "ctgp_missing_baseline");
            }
        }

        if aborted() {
            return self.abort_reconcile();
        }

        // Reconcile NVIDIA Dynamic Boost
        if let Some(watts) = latest.profile.nvidia_dynamic_boost_w {
            match self.apply_platform_dynamic_boost(watts) {
                Ok(()) | Err(PlatformError::Unsupported(_)) => {}
                Err(err) => {
                    warn!(watts, error = %err, "reconcile: apply_platform_dynamic_boost failed");
                    repair_ok = false;
                }
            }
        } else if undo.wrote_dynamic_boost {
            if let Some(prev_db) = latest.hw_dynamic_boost.or(undo.prev_dynamic_boost_w) {
                match self.apply_platform_dynamic_boost(prev_db) {
                    Ok(()) | Err(PlatformError::Unsupported(_)) => {}
                    Err(err) => {
                        warn!(prev_db, error = %err, "reconcile: restore dynamic boost failed");
                        repair_ok = false;
                    }
                }
            } else {
                fail_repair(&mut repair_ok, "dynamic_boost_missing_baseline");
            }
        }

        if aborted() {
            return self.abort_reconcile();
        }

        // Reconcile Keyboard (no swallowed errors)
        if Self::profile_has_keyboard(&latest.profile) {
            if self
                .apply_profile_keyboard_for_reconcile(
                    &latest.profile,
                    None,
                    allow_during_shutdown_rollback,
                    true,
                )
                .is_err()
            {
                warn!("reconcile: apply_profile_keyboard failed");
                repair_ok = false;
            }
        } else if undo.wrote_kb {
            let direct_kb_committed =
                self.kb_direct_commit_seq.load(Ordering::SeqCst) != undo.pre_kb_direct_commit_seq;
            let kb_target = if direct_kb_committed {
                latest
                    .hw_kb
                    .clone()
                    .or_else(|| self.lock_mutex(&self.last_direct_kb_snapshot).clone())
            } else {
                latest.hw_kb.clone().or_else(|| undo.prev_kb.clone())
            };
            if let Some(ref prev) = kb_target {
                if !self.restore_keyboard_rollback(prev, None) {
                    warn!("reconcile: restore_keyboard_rollback failed");
                    repair_ok = false;
                }
            } else {
                fail_repair(&mut repair_ok, "keyboard_missing_baseline");
            }
        }

        if aborted() {
            return self.abort_reconcile();
        }

        let mut effective_latest = latest.profile.clone();
        if effective_latest.display.use_brightness {
            let direct_brightness_committed =
                self.brightness_direct_commit_seq.load(Ordering::SeqCst)
                    != undo.pre_brightness_direct_commit_seq;
            if let Some(hw_brightness) = latest.hw_brightness.or_else(|| {
                direct_brightness_committed
                    .then(|| *self.lock_mutex(&self.last_direct_brightness))
                    .flatten()
            }) {
                effective_latest.display.brightness = hw_brightness;
            }
        }
        if !self.apply_fan_and_device_state_locked_checked(
            &effective_latest,
            true,
            allow_during_shutdown_rollback,
        ) {
            fail_repair(&mut repair_ok, "fan_device_apply_failed");
        }
        if aborted() {
            return self.abort_reconcile();
        }

        if repair_ok {
            ApplyOutcome::SupersededReconciled
        } else {
            if !aborted() {
                self.sync_active_profile_from_hw_readback();
            }
            *self.lock_mutex(&self.last_applied_profile_state) = None;
            *self.lock_mutex(&self.cpu_policy_applied_rev) = None;
            self.set_mode_reapply_pending(true);
            self.defer_facade_partial_degraded();
            warn!("reconcile_to_latest_committed returning Failed");
            ApplyOutcome::Failed
        }
    }
}

#[cfg(test)]
mod r2_r3_01_direct_commit_rollback_tests {
    use super::*;
    use crate::backend::{LidPolicyConfig, UccdDependencies};
    use std::sync::Arc;
    use std::time::Duration;
    use ucc_config::ConfigManager;
    use ucc_dbus::UccdBackend;
    use ucc_hardware::{
        default_process_runner, MockPlatformBackend, MockSysfs, PlatformBackend,
        PlatformCapabilities, PowerDeviceController, Sysfs, TelemetryConfig,
    };
    use ucc_lighting::MockLightingTransport;

    #[test]
    fn r2_r3_01_rollback_does_not_overwrite_concurrent_direct_webcam_and_brightness_commits() {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        sysfs.set_file(
            tmp.path()
                .join("sys/class/backlight/intel_backlight/max_brightness"),
            "100",
        );
        sysfs.set_file(
            tmp.path()
                .join("sys/class/backlight/intel_backlight/brightness"),
            "50",
        );
        let mut caps = PlatformCapabilities::default();
        caps.device.vendor = ucc_hardware::DeviceVendor::Uniwill;
        caps.device.webcam_switch = true;
        let platform = Arc::new(MockPlatformBackend::new(caps));
        platform.set_webcam(true).unwrap();
        let lighting = Arc::new(MockLightingTransport::new());
        let backend = LiveUccdBackend::new(UccdDependencies {
            device_name: "Test Laptop".into(),
            platform: platform.clone(),
            sysfs: sysfs as Arc<dyn Sysfs>,
            lighting_transport: lighting,
            config_manager: ConfigManager::with_custom_path(tmp.path().join("settings.json")),
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::new(
                tmp.path().join("sys"),
                tmp.path().join("proc"),
                default_process_runner(),
                tmp.path().join("bin"),
            ),
            lid_policy: LidPolicyConfig {
                ignore_lid_on_ac: true,
                ac_unplug_debounce: Duration::from_secs(3),
            },
        });
        backend.activate_hardware();

        // Simulate a profile transaction that snapshotted pre-tx webcam=true, brightness=50
        // and pre-tx direct-commit seqs before writing webcam=true / brightness=80.
        let undo = TxUndo {
            prev_webcam: Some(true),
            wrote_webcam: true,
            pre_webcam_direct_commit_seq: backend.webcam_direct_commit_seq.load(Ordering::SeqCst),
            prev_brightness: Some(50),
            wrote_brightness: true,
            pre_brightness_direct_commit_seq: backend
                .brightness_direct_commit_seq
                .load(Ordering::SeqCst),
            ..TxUndo::default()
        };

        // Concurrent direct user commits occur before the profile transaction rolls back.
        assert!(backend.set_webcam(false));
        assert!(backend.set_display_brightness(25));
        assert!(!platform.read_webcam().unwrap());
        assert_eq!(backend.get_display_brightness(), 25);

        // Rolling back the failed profile transaction must preserve the concurrent direct commits
        // (webcam=false, brightness=25) instead of clobbering them with stale undo baselines.
        assert!(backend.rollback_tx(undo, None));
        assert!(
            !platform.read_webcam().unwrap(),
            "rollback must not clobber concurrent direct set_webcam(false)"
        );
        assert_eq!(
            backend.get_display_brightness(),
            25,
            "rollback must not clobber concurrent direct set_display_brightness(25)"
        );

        backend.shutdown();
    }

    #[test]
    fn r3_r3_01_reconcile_to_latest_preserves_direct_brightness_when_latest_profile_manages_brightness(
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let sysfs = Arc::new(MockSysfs::new());
        sysfs.set_file(
            tmp.path()
                .join("sys/class/backlight/intel_backlight/max_brightness"),
            "100",
        );
        sysfs.set_file(
            tmp.path()
                .join("sys/class/backlight/intel_backlight/brightness"),
            "80",
        );
        let mut caps = PlatformCapabilities::default();
        caps.device.vendor = ucc_hardware::DeviceVendor::Uniwill;
        let platform = Arc::new(MockPlatformBackend::new(caps));
        let lighting = Arc::new(MockLightingTransport::new());
        let backend = LiveUccdBackend::new(UccdDependencies {
            device_name: "Test Laptop".into(),
            platform,
            sysfs: sysfs as Arc<dyn Sysfs>,
            lighting_transport: lighting,
            config_manager: ConfigManager::with_custom_path(tmp.path().join("settings.json")),
            sys_root: tmp.path().to_path_buf(),
            telemetry_config: TelemetryConfig {
                sys_root: tmp.path().to_path_buf(),
                ..Default::default()
            },
            power_devices: PowerDeviceController::new(
                tmp.path().join("sys"),
                tmp.path().join("proc"),
                default_process_runner(),
                tmp.path().join("bin"),
            ),
            lid_policy: LidPolicyConfig {
                ignore_lid_on_ac: true,
                ac_unplug_debounce: Duration::from_secs(3),
            },
        });
        backend.activate_hardware();

        // Commit a profile that manages display.brightness = 80.
        let mut p1 = backend.read_rw(&backend.active_profile).clone();
        p1.display.use_brightness = true;
        p1.display.brightness = 80;
        backend.sync_latest_committed_profile(&p1);
        {
            let mut latest = backend.lock_mutex(&backend.latest_committed_profile);
            if let Some(ref mut rec) = *latest {
                rec.hw_brightness = Some(80);
            }
        }

        // Direct user brightness commit changes hardware to 30 without mutating profile.display.brightness.
        let mut undo = TxUndo {
            pre_brightness_direct_commit_seq: backend
                .brightness_direct_commit_seq
                .load(Ordering::SeqCst),
            ..TxUndo::default()
        };
        assert!(backend.set_display_brightness(30));
        assert_eq!(backend.get_display_brightness(), 30);

        // Superseded profile transaction reconciles to latest committed profile:
        // must preserve direct brightness 30 instead of overwriting with stale 80.
        let guard = backend.lock_mutex(&backend.hw_reconcile_lock);
        let outcome = backend.reconcile_to_latest_committed_locked(&mut undo, &guard);
        drop(guard);
        assert!(
            matches!(outcome, ApplyOutcome::SupersededReconciled),
            "expected SupersededReconciled, got {outcome:?}"
        );
        assert_eq!(
            backend.get_display_brightness(),
            30,
            "reconcile_to_latest_committed must not clobber direct set_display_brightness(30)"
        );

        backend.shutdown();
    }
}
