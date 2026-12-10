// SPDX-License-Identifier: GPL-3.0-or-later
//! TempProfile and TempFanCurves cross-domain reconciliation helpers for `ActionExecutor`.

use std::sync::atomic::Ordering;

use ucc_contracts::{ActionError, ActionErrorCode, LeaseResource, LifecycleState};
use ucc_core::clock::BootTimestamp;

use crate::executor::ActionExecutor;
use crate::executor_helpers::{
    effective_temp_or_base, hardware_unavailable_error, journal_recovery_blocked_error,
    lease_temp_profile_id, ReconcileProfileOutcome,
};
use crate::state::TransitionStatus;

impl ActionExecutor {
    /// Reconciles `TempProfile` hardware + `StateStore` state under per-domain
    /// `profile_io_lock` WITHOUT holding `dispatch_lock` across blocking I/O (`R5-5`, `F-11`).
    pub(crate) fn reconcile_temp_profile_io_locked(
        &self,
        mut now_ns: u64,
        mut now_boot: BootTimestamp,
        degrade_on_error: bool,
        allow_clear_degraded: bool,
        pre_applied: Option<String>,
        mut switched: Option<&mut bool>,
    ) -> Result<ReconcileProfileOutcome, ActionError> {
        const MAX_PASSES: usize = 8;
        let mut applied_any: Option<String> = pre_applied;
        for _ in 0..MAX_PASSES {
            let pre_err = if self.read_only_preview.load(Ordering::Acquire) {
                Some(ActionError::non_retryable(
                    ActionErrorCode::ReadOnlyPreview,
                    "TempProfile reconciliation blocked in ReadOnlyPreview mode",
                ))
            } else {
                let snap = self.state_store.load();
                if self.is_exec_blocked(&snap) {
                    Some(hardware_unavailable_error())
                } else if snap.applied.durability_unknown {
                    Some(journal_recovery_blocked_error())
                } else {
                    None
                }
            };
            if let Some(err) = pre_err {
                if applied_any.is_some() {
                    self.mark_reconcile_partial_degraded();
                    return if degrade_on_error {
                        Err(err)
                    } else {
                        Ok(ReconcileProfileOutcome {
                            applied: applied_any,
                            degraded: true,
                        })
                    };
                }
                return Err(err);
            }
            let snap = self.state_store.load();
            let next_lease = self.lease_manager.effective_lease_dual(
                &LeaseResource::TempProfile,
                now_ns,
                now_boot,
            );
            let target_profile =
                effective_temp_or_base(next_lease.as_ref(), &snap.desired.base_profile_id);
            if snap.desired.active_profile_id == target_profile {
                drop(snap);
                if let Some(applied_id) = applied_any.clone() {
                    let (rev, _) = self.state_store.commit_transition(|st| {
                        st.desired.revisions.profile_gen =
                            st.desired.revisions.profile_gen.saturating_add(1);
                        self.maybe_mark_converged(st, allow_clear_degraded);
                        st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                        st.applied.committed_at_ns = st.applied.committed_at_ns.max(now_ns);
                    });
                    self.publish_profile_applied(applied_id, rev);
                }
                return Ok(ReconcileProfileOutcome {
                    applied: applied_any,
                    degraded: false,
                });
            }
            let target_profile = target_profile.to_owned();
            drop(snap);

            let Some(port) = self.hardware_port.as_ref() else {
                let err = ActionError::non_retryable(
                    ActionErrorCode::CapabilityUnavailable,
                    "ActionHardwarePort is not bound on ActionExecutor",
                );
                if applied_any.is_some() {
                    self.mark_reconcile_partial_degraded();
                    return if degrade_on_error {
                        Err(err)
                    } else {
                        Ok(ReconcileProfileOutcome {
                            applied: applied_any,
                            degraded: true,
                        })
                    };
                }
                return Err(err);
            };
            let io_res = if let Some(temp_id) = lease_temp_profile_id(next_lease.as_ref()) {
                port.apply_temp_profile(temp_id)
            } else {
                port.clear_temp_profile()
            };
            if let Err(err) = io_res {
                if degrade_on_error || applied_any.is_some() {
                    self.mark_reconcile_partial_degraded();
                }
                return if applied_any.is_some() && !degrade_on_error {
                    Ok(ReconcileProfileOutcome {
                        applied: applied_any,
                        degraded: true,
                    })
                } else {
                    Err(err)
                };
            }

            let post_io_now_ns = self.clock.awake_now().as_nanos();
            let post_io_now_boot = self.clock.boot_now();
            let mut committed = false;
            let (rev, _) = self.state_store.commit_transition(|st| {
                let post_eff = self.lease_manager.effective_lease_dual(
                    &LeaseResource::TempProfile,
                    post_io_now_ns,
                    post_io_now_boot,
                );
                let matches_target =
                    effective_temp_or_base(post_eff.as_ref(), &st.desired.base_profile_id)
                        == target_profile;
                st.desired.active_profile_id = target_profile.clone();
                if matches_target {
                    st.desired.revisions.profile_gen =
                        st.desired.revisions.profile_gen.saturating_add(1);
                    self.maybe_mark_converged(st, allow_clear_degraded);
                    committed = true;
                }
                st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                st.applied.committed_at_ns = st.applied.committed_at_ns.max(post_io_now_ns);
            });
            if let Some(flag) = switched.as_deref_mut() {
                *flag = true;
            }
            applied_any = Some(target_profile.clone());
            if committed {
                self.publish_profile_applied(target_profile.clone(), rev);
                return Ok(ReconcileProfileOutcome {
                    applied: Some(target_profile),
                    degraded: false,
                });
            }
            now_ns = post_io_now_ns;
            now_boot = post_io_now_boot;
        }
        self.mark_reconcile_partial_degraded();
        Ok(ReconcileProfileOutcome {
            applied: applied_any,
            degraded: true,
        })
    }

    pub(crate) fn reconcile_temp_profile_and_fan_io(
        &self,
        needs_temp: bool,
        needs_fan: bool,
    ) -> (Result<Option<String>, ActionError>, Result<(), ActionError>) {
        let start_degrade_epoch = self.reconcile_degrade_epoch.load(Ordering::Acquire);
        let (pre_key, pre_epoch) = if needs_temp {
            self.applied_temp_fan_snapshot()
        } else {
            (None, 0)
        };
        let mut profile_switched = false;
        let temp_raw = if needs_temp {
            let _profile_io = self
                .profile_io_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let now_ns = self.clock.awake_now().as_nanos();
            let now_boot = self.clock.boot_now();
            self.reconcile_temp_profile_io_locked(
                now_ns,
                now_boot,
                true,
                false,
                None,
                Some(&mut profile_switched),
            )
        } else {
            Ok(ReconcileProfileOutcome {
                applied: None,
                degraded: false,
            })
        };
        let profile_degraded = temp_raw.is_err() || matches!(&temp_raw, Ok(r) if r.degraded);
        let temp_res = match temp_raw {
            Ok(r) if r.degraded => Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "TempProfile reconciliation exhausted retry passes",
            )),
            Ok(r) => Ok(r.applied),
            Err(e) => Err(e),
        };
        let cooling_gen_before = self.state_store.load().desired.revisions.cooling_gen;
        let fan_res = if profile_switched {
            if self.reconcile_temp_fan_after_profile_switch(
                pre_key,
                pre_epoch,
                (!profile_degraded).then_some(false),
            ) {
                Err(ActionError::retryable(
                    ActionErrorCode::HardwareUnavailable,
                    "post-switch TempFanCurves reconciliation degraded",
                ))
            } else {
                Ok(())
            }
        } else if needs_fan || self.needs_temp_fan_curves_reconcile() {
            let _fan_io = self
                .fan_curves_io_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match self.reconcile_temp_fan_curves_io_locked(
                true,
                false,
                (!profile_degraded).then_some(false),
            ) {
                Ok(true) => Err(ActionError::retryable(
                    ActionErrorCode::HardwareUnavailable,
                    "TempFanCurves reconciliation exhausted retry passes",
                )),
                Ok(false) => Ok(()),
                Err(e) => Err(e),
            }
        } else {
            Ok(())
        };
        let fan_did_io =
            self.state_store.load().desired.revisions.cooling_gen != cooling_gen_before;
        let did_any_io = matches!(&temp_res, Ok(Some(_))) || profile_switched || fan_did_io;
        if !profile_degraded && fan_res.is_ok() && did_any_io {
            let now_ns = self.clock.awake_now().as_nanos();
            let now_boot = self.clock.boot_now();
            let snap = self.state_store.load();
            if snap.transition_status == TransitionStatus::PartialDegraded
                && self.reconcile_degrade_epoch.load(Ordering::Acquire) == start_degrade_epoch
                && !self.needs_temp_profile_reconcile(false, now_ns, now_boot)
                && !self.needs_temp_fan_reconcile(false, now_ns, now_boot)
                && snap.observed.lifecycle == LifecycleState::Running
                && !snap.applied.startup_degraded
                && !snap.applied.mode_reapply_pending
                && !snap.applied.durability_unknown
            {
                let mut converged = false;
                let (rev, _) = self.state_store.commit_transition(|st| {
                    if self.reconcile_degrade_epoch.load(Ordering::Acquire) == start_degrade_epoch {
                        self.maybe_mark_converged(st, true);
                        converged = *st.transition_status == TransitionStatus::Converged;
                    }
                });
                if converged {
                    self.event_bus.notify_stream(rev);
                }
            }
        }
        (temp_res, fan_res)
    }

    pub(crate) fn reconcile_temp_fan_after_profile_switch(
        &self,
        pre_switch_applied_key: Option<(u64, u64)>,
        pre_switch_clear_epoch: u64,
        converge: Option<bool>,
    ) -> bool {
        let _fan_io = self
            .fan_curves_io_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (revoked_any, has_remaining_fan_lease, post_ns) = {
            let _dispatch = self.dispatch_lock.lock().unwrap_or_else(|e| e.into_inner());
            let post_ns = self.clock.awake_now().as_nanos();
            let post_boot = self.clock.boot_now();
            let revoked = self.lease_manager.revoke_profile_bound_with_snapshots_dual(
                &LeaseResource::TempFanCurves,
                post_ns,
                post_boot,
            );
            let remaining = self.lease_manager.effective_lease_dual(
                &LeaseResource::TempFanCurves,
                post_ns,
                post_boot,
            );
            (!revoked.is_empty(), remaining.is_some(), post_ns)
        };
        let (current_applied_key, current_clear_epoch) = self.applied_temp_fan_snapshot();
        let concurrent_fan_write = current_applied_key.is_some()
            && (current_applied_key != pre_switch_applied_key
                || current_clear_epoch != pre_switch_clear_epoch);
        if !concurrent_fan_write {
            self.clear_applied_temp_fan_lease();
        }
        let cooling_gen_before = self.state_store.load().desired.revisions.cooling_gen;
        let degraded = if has_remaining_fan_lease || concurrent_fan_write {
            match self.reconcile_temp_fan_curves_io_locked(true, concurrent_fan_write, converge) {
                Ok(degraded) => degraded,
                Err(_) => {
                    self.mark_reconcile_partial_degraded();
                    true
                }
            }
        } else {
            false
        };
        if !degraded
            && (revoked_any || (!concurrent_fan_write && current_applied_key.is_some()))
            && self.state_store.load().desired.revisions.cooling_gen == cooling_gen_before
        {
            let (rev, _) = self.state_store.commit_transition(|st| {
                st.desired.revisions.cooling_gen =
                    st.desired.revisions.cooling_gen.saturating_add(1);
                st.applied.committed_gen = st.applied.committed_gen.saturating_add(1);
                st.applied.committed_at_ns = st.applied.committed_at_ns.max(post_ns);
            });
            self.event_bus.notify_stream(rev);
        }
        degraded
    }
}
