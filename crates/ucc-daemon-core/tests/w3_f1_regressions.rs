// SPDX-License-Identifier: GPL-3.0-or-later
//! Regression tests for W3-01, W3-03, and W3-09 in `ucc-daemon-core`.

use std::fs;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::Duration;

use serde_json::json;
use ucc_contracts::{
    ActionEnvelope, ActionError, ActionErrorCode, ActionOrigin, ActionOutcome, ActionPayload,
    ActionRequest, AuthContext, CallerPrincipal, CoreCommand, JournalEntry, LeasePriority,
    LeaseRequest, LeaseResource, LeaseScope, LeaseSpec, LifecycleState, OpId, PrivilegeLevel,
    ResourceKey, ResourceValue, TrustZone, WriteState, CONTRACT_VERSION,
};
use ucc_core::clock::{BootTimestamp, DeterministicClock, MockDeterministicClock};
use ucc_daemon_core::{
    ActionExecutor, ActionHardwarePort, ArbiterLimits, CapabilityRegistry, EventBus,
    HardwareArbiter, LeaseManager, StateStore, TxJournal, MAX_JOURNAL_BYTES,
};

fn admin_auth() -> AuthContext {
    AuthContext {
        principal: CallerPrincipal::unix_uid(0, Some(":1.42".to_string())),
        granted: PrivilegeLevel::ManageHardware,
        trust_zone: TrustZone::Zone3UserSession,
    }
}

fn make_env(
    correlation_id: u64,
    payload: ActionPayload,
    idempotency_key: Option<&str>,
    lease: Option<LeaseSpec>,
) -> ActionEnvelope {
    ActionEnvelope {
        correlation_id,
        origin: ActionOrigin::Dbus {
            sender: ":1.42".to_string(),
            uid: 0,
        },
        auth: admin_auth(),
        session: None,
        request: ActionRequest {
            schema_version: CONTRACT_VERSION,
            id: payload.action_id(),
            idempotency_key: idempotency_key.map(ToOwned::to_owned),
            expected_revision: None,
            deadline_ms: None,
            lease,
            payload,
        },
    }
}

fn running_store() -> Arc<StateStore> {
    let store = Arc::new(StateStore::default());
    store.commit_transition(|st| {
        st.observed.lifecycle = LifecycleState::Running;
        st.desired.base_profile_id = "default".to_string();
        st.desired.active_profile_id = "default".to_string();
    });
    store
}

// ===========================================================================
// W3-01 (a): Pre-existing durability_unknown == true must NOT false-promote
// non-profile commands on ambiguous I/O errors.
// ===========================================================================
#[test]
fn w3_01a_preexisting_durability_unknown_does_not_false_promote_non_profile_commands() {
    struct CleanFailPort;
    impl ActionHardwarePort for CleanFailPort {
        fn set_display_brightness(&self, _percent: u8) -> Result<(), ActionError> {
            Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "clean pre-write display failure",
            ))
        }
        fn execute_domain_command(
            &self,
            _cmd: &CoreCommand,
            _auth: &AuthContext,
            _session: Option<&ucc_contracts::SessionIdentity>,
            _lease: Option<&LeaseSpec>,
            _now_awake_ns: u64,
        ) -> Result<serde_json::Value, ActionError> {
            Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "clean pre-write fan failure",
            ))
        }
    }

    let store = running_store();
    store.commit_transition(|st| {
        st.applied.durability_unknown = true;
    });
    assert!(store.load().applied.durability_unknown);

    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let clock = Arc::new(MockDeterministicClock::new(
        [0x11; 16], 1_000_000, 1_000_000, 0,
    ));
    let exec = ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::new(LeaseManager::default()),
        arbiter,
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        clock as Arc<dyn DeterministicClock>,
        false,
        Arc::new(CleanFailPort),
    );

    let r_bright = exec.execute(make_env(
        1,
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 55 }),
        Some("w3-01a-bright"),
        None,
    ));
    assert!(
        matches!(
            r_bright.outcome,
            ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::HardwareUnavailable
        ),
        "SetDisplayBrightness must be Rejected, not OutcomeUnknown when durability_unknown was already true: {:?}",
        r_bright.outcome
    );
    assert_eq!(
        exec.unresolved_idempotency_count(),
        0,
        "idempotency key must not be pinned on clean Rejected"
    );

    let r_fan = exec.execute(make_env(
        2,
        ActionPayload::Core(CoreCommand::AcquireLease {
            resource: LeaseResource::TempFanCurves,
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(30_000),
            payload: json!({ "fan_profiles_json": "[]" }),
        }),
        Some("w3-01a-fan"),
        None,
    ));
    assert!(
        matches!(
            r_fan.outcome,
            ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::HardwareUnavailable
        ),
        "AcquireLease(TempFanCurves) must be Rejected, not OutcomeUnknown: {:?}",
        r_fan.outcome
    );
    assert!(
        exec.get_active_leases_dto().leases.is_empty(),
        "TempFanCurves lease must be rolled back on clean Rejected"
    );
    assert_eq!(exec.unresolved_idempotency_count(), 0);
}

// ===========================================================================
// W3-01 (b): Cross-thread ActionHardwarePort (like ScopedLiveHardwarePort)
// calling mark_unknown_outcome() or setting durability_unknown: false -> true
// on a worker thread must be detected as OutcomeUnknown, without poisoning a
// subsequent queued command on the same domain lock.
// ===========================================================================
#[test]
fn w3_01b_cross_thread_port_unknown_outcome_and_durability_transition_detected() {
    struct CrossThreadPort {
        store: Arc<StateStore>,
        mode: AtomicUsize, // 0 = worker mark_unknown, 1 = worker durability_unknown=true, 2 = clean fail
        first_entered: Arc<Barrier>,
        allow_first_finish: AtomicBool,
    }
    impl ActionHardwarePort for CrossThreadPort {
        fn set_display_brightness(&self, _percent: u8) -> Result<(), ActionError> {
            let mode = self.mode.load(Ordering::SeqCst);
            if mode == 0 {
                let store = Arc::clone(&self.store);
                std::thread::spawn(move || {
                    store.commit_transition(|st| {
                        st.mark_unknown_outcome();
                    });
                })
                .join()
                .expect("worker join");
                if self.allow_first_finish.load(Ordering::SeqCst) {
                    self.first_entered.wait();
                }
                return Err(ActionError::retryable(
                    ActionErrorCode::HardwareUnavailable,
                    "cross-thread ambiguous brightness write",
                ));
            }
            Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "clean brightness failure",
            ))
        }

        fn apply_temp_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
            let store = Arc::clone(&self.store);
            std::thread::spawn(move || {
                store.commit_transition(|st| {
                    // Transition durability_unknown: false -> true without mark_unknown_outcome().
                    st.applied.durability_unknown = true;
                });
            })
            .join()
            .expect("worker join");
            Err(ActionError::retryable(
                ActionErrorCode::HardwareUnavailable,
                "cross-thread journal durability unknown",
            ))
        }
    }

    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let clock = Arc::new(MockDeterministicClock::new(
        [0x12; 16], 1_000_000, 1_000_000, 0,
    ));
    let port = Arc::new(CrossThreadPort {
        store: Arc::clone(&store),
        mode: AtomicUsize::new(0),
        first_entered: Arc::new(Barrier::new(2)),
        allow_first_finish: AtomicBool::new(false),
    });
    let exec = Arc::new(ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::new(LeaseManager::default()),
        arbiter,
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        clock as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&port) as Arc<dyn ActionHardwarePort>,
    ));

    // 1. Cross-thread mark_unknown_outcome() while durability_unknown == false -> OutcomeUnknown.
    let r1 = exec.execute(make_env(
        11,
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 70 }),
        Some("w3-01b-cross-mark"),
        None,
    ));
    assert!(
        matches!(
            r1.outcome,
            ActionOutcome::OutcomeUnknown { correlation_id: 11 }
        ),
        "cross-thread mark_unknown_outcome() must produce OutcomeUnknown, got {:?}",
        r1.outcome
    );
    assert!(!store.load().applied.durability_unknown);
    assert_eq!(exec.unresolved_idempotency_count(), 1);

    // 2. Subsequent clean failure on the same domain must NOT be poisoned by r1.
    port.mode.store(2, Ordering::SeqCst);
    let r2 = exec.execute(make_env(
        12,
        ActionPayload::Core(CoreCommand::SetDisplayBrightness { percent: 75 }),
        Some("w3-01b-clean-after"),
        None,
    ));
    assert!(
        matches!(
            r2.outcome,
            ActionOutcome::Rejected(ref e) if e.code == ActionErrorCode::HardwareUnavailable
        ),
        "subsequent clean failure must be Rejected, got {:?}",
        r2.outcome
    );
    assert_eq!(exec.unresolved_idempotency_count(), 1);

    // 3. Cross-thread durability_unknown: false -> true -> OutcomeUnknown (lease preserved).
    let r3 = exec.execute(make_env(
        13,
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "gaming".to_string(),
        }),
        Some("w3-01b-cross-dur"),
        Some(LeaseSpec {
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(30_000),
        }),
    ));
    assert!(
        matches!(
            r3.outcome,
            ActionOutcome::OutcomeUnknown { correlation_id: 13 }
        ),
        "cross-thread durability_unknown false->true must produce OutcomeUnknown, got {:?}",
        r3.outcome
    );
    assert!(store.load().applied.durability_unknown);
    assert_eq!(exec.get_active_leases_dto().leases.len(), 1);
    assert_eq!(exec.unresolved_idempotency_count(), 2);
}

// ===========================================================================
// W3-03: TxJournal::compact_locked must reject output > MAX_JOURNAL_BYTES,
// remove the temp file, and leave the original journal intact & replayable.
// ===========================================================================
#[test]
fn w3_03_compact_locked_rejects_output_exceeding_max_journal_bytes_without_corrupting_journal() {
    let dir = std::env::temp_dir().join(format!(
        "ucc_w3_03_compact_limit_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time")
            .as_nanos()
    ));
    fs::create_dir_all(&dir).expect("mkdir");
    let journal_path = dir.join("tx.jsonl");
    let journal = TxJournal::new_with_boot_id(&journal_path, [0x33; 16]);

    // Fill journal with unresolved Dispatched entries until very close to MAX_JOURNAL_BYTES.
    let chunk_payload = "x".repeat(64 * 1024);
    let mut op_seq = 1u64;
    loop {
        let cur_len = fs::metadata(&journal_path).map(|m| m.len()).unwrap_or(0) as usize;
        let remaining = MAX_JOURNAL_BYTES.saturating_sub(cur_len);
        if remaining < 1024 {
            break;
        }
        let payload = if remaining > 70 * 1024 {
            chunk_payload.clone()
        } else {
            // Leave ~300 bytes of headroom so the journal itself is valid and < MAX_JOURNAL_BYTES.
            let target = remaining.saturating_sub(512);
            if target < 32 {
                break;
            }
            "y".repeat(target)
        };
        let entry = JournalEntry {
            op_id: OpId(op_seq),
            resource: ResourceKey(format!("res_{op_seq}")),
            expected_resource_rev: 0,
            baseline_value: ResourceValue::Text(String::new()),
            target_value: ResourceValue::Text(payload),
            state: WriteState::Dispatched,
        };
        journal.append_durable(1, &entry).expect("append filler");
        op_seq += 1;
    }

    let orig_len = fs::metadata(&journal_path).expect("meta").len() as usize;
    assert!(orig_len <= MAX_JOURNAL_BYTES);
    assert!(
        MAX_JOURNAL_BYTES - orig_len < 2048,
        "expected journal close to MAX_JOURNAL_BYTES, remaining = {}",
        MAX_JOURNAL_BYTES - orig_len
    );

    // Trigger compact_skipped_with_barrier with an extra_barrier that pushes total > MAX_JOURNAL_BYTES.
    let skipped_entry = JournalEntry {
        op_id: OpId(900_001),
        resource: ResourceKey("skipped_res".to_string()),
        expected_resource_rev: 0,
        baseline_value: ResourceValue::Bool(false),
        target_value: ResourceValue::Bool(true),
        state: WriteState::ConfirmedNotApplied,
    };
    let large_barrier = JournalEntry {
        op_id: OpId(900_002),
        resource: ResourceKey("__tx_persisted__".to_string()),
        expected_resource_rev: 0,
        baseline_value: ResourceValue::Text(String::new()),
        target_value: ResourceValue::Text("b".repeat(4096)),
        state: WriteState::ConfirmedApplied,
    };

    let err = journal
        .compact_skipped_with_barrier(2, &[skipped_entry], Some(&large_barrier))
        .expect_err("compact_locked must reject output exceeding MAX_JOURNAL_BYTES");
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(
        err.to_string().contains("MAX_JOURNAL_BYTES"),
        "error message should mention MAX_JOURNAL_BYTES: {err}"
    );

    // Temp file must be cleaned up and original journal must remain intact and replayable.
    let entries_in_dir: Vec<_> = fs::read_dir(&dir)
        .expect("read_dir")
        .map(|e| e.expect("dir entry").file_name())
        .collect();
    assert_eq!(
        entries_in_dir.len(),
        1,
        "compaction temp file must be removed on error: {entries_in_dir:?}"
    );
    assert_eq!(
        fs::metadata(&journal_path).expect("meta").len() as usize,
        orig_len
    );
    let replay = journal
        .replay_and_recover()
        .expect("original journal must remain readable after failed compaction");
    assert_eq!(replay.unresolved_tx_ids, vec![1]);

    let _ = fs::remove_dir_all(&dir);
}

// ===========================================================================
// W3-09: Dual-clock lease revoke, rollback restore, and effective_power_inhibit_rank
// must honor OpDeadline::Boot after S3 sleep (awake_ns unchanged, boot_ns advanced).
// ===========================================================================
#[test]
fn w3_09_dual_clock_revoke_restore_and_power_inhibit_rank_after_s3_sleep() {
    let lm = LeaseManager::default();
    let boot_id = [0x99; 16];
    let awake_ns = 10_000_000_000u64; // 10s awake
    let boot_t0 = BootTimestamp::new(boot_id, 10_000_000_000); // 10s boot
    let boot_t1 = BootTimestamp::new(boot_id, 20_000_000_000); // 20s boot
                                                               // Simulate 90s of S3 sleep: awake_ns stays 10s, boot_ns jumps to 100s.
    let boot_after_s3 = BootTimestamp::new(boot_id, 100_000_000_000);

    let auth = admin_auth();

    // 1. effective_power_inhibit_rank_dual prunes Boot-expired high-rank lease after S3.
    lm.acquire_with_deadline(
        LeaseRequest {
            resource: LeaseResource::PowerInhibit,
            scope: LeaseScope::ExplicitOrProfileBound,
            priority: LeasePriority::User,
            principal: auth.principal.clone(),
            session: None,
            ttl_ms: Some(30_000), // expires at boot = 40s
            revoke_on_power_state_change: false,
            is_active_console: false,
            payload: json!({ "rank": 50 }),
        },
        awake_ns,
        boot_t0,
        true,
    )
    .expect("acquire high rank");
    lm.acquire_with_deadline(
        LeaseRequest {
            resource: LeaseResource::PowerInhibit,
            scope: LeaseScope::ExplicitOrProfileBound,
            priority: LeasePriority::User,
            principal: auth.principal.clone(),
            session: None,
            ttl_ms: Some(200_000), // expires at boot = 210s
            revoke_on_power_state_change: false,
            is_active_console: false,
            payload: json!({ "rank": 10 }),
        },
        awake_ns,
        boot_t0,
        true,
    )
    .expect("acquire low rank");

    assert_eq!(
        lm.effective_power_inhibit_rank_dual(awake_ns, boot_t1),
        Some(50)
    );
    assert_eq!(
        lm.effective_power_inhibit_rank_dual(awake_ns, boot_after_s3),
        Some(10),
        "expired Boot PowerInhibit lease must be pruned after S3 sleep"
    );

    // 2. revoke_profile_bound_authorized_with_snapshots_at_dual prunes Boot-expired lease first.
    let lm2 = LeaseManager::default();
    lm2.acquire_with_deadline(
        LeaseRequest {
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::ExplicitOrProfileBound,
            priority: LeasePriority::User,
            principal: auth.principal.clone(),
            session: None,
            ttl_ms: Some(30_000), // expires at boot = 40s
            revoke_on_power_state_change: true,
            is_active_console: false,
            payload: json!({ "profile_id": "turbo" }),
        },
        awake_ns,
        boot_t0,
        true,
    )
    .expect("acquire temp profile");

    let revoked_after_s3 = lm2.revoke_profile_bound_authorized_with_snapshots_at_dual(
        &LeaseResource::TempProfile,
        &auth,
        Some(awake_ns),
        Some(boot_after_s3),
    );
    assert!(
        revoked_after_s3.is_empty(),
        "Boot-expired lease after S3 must not be counted as revoked"
    );
    assert!(lm2.is_empty());

    // 3. restore_removed_snapshots_at_dual must NOT resurrect a Boot-expired snapshot after S3.
    let lm3 = LeaseManager::default();
    lm3.acquire_with_deadline(
        LeaseRequest {
            resource: LeaseResource::TempProfile,
            scope: LeaseScope::ExplicitOrProfileBound,
            priority: LeasePriority::User,
            principal: auth.principal.clone(),
            session: None,
            ttl_ms: Some(30_000), // expires at boot = 40s
            revoke_on_power_state_change: true,
            is_active_console: false,
            payload: json!({ "profile_id": "turbo" }),
        },
        awake_ns,
        boot_t0,
        true,
    )
    .expect("acquire");
    let revoked_before_s3 = lm3.revoke_profile_bound_authorized_with_snapshots_at_dual(
        &LeaseResource::TempProfile,
        &auth,
        Some(awake_ns),
        Some(boot_t1),
    );
    assert_eq!(revoked_before_s3.len(), 1);
    lm3.restore_removed_snapshots_at_dual(revoked_before_s3, Some(awake_ns), Some(boot_after_s3));
    assert_eq!(
        lm3.active_count_dual(awake_ns, boot_after_s3),
        0,
        "expired Boot lease must not be resurrected by restore_removed_snapshots_at_dual"
    );
    assert!(lm3.is_empty());

    // 4. restore_snapshot_at_dual must NOT resurrect an overwritten Boot-expired lease after S3.
    let lm4 = LeaseManager::default();
    let (_, prev0) = lm4
        .acquire_with_deadline(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: auth.principal.clone(),
                session: None,
                ttl_ms: Some(30_000), // L1 expires at boot = 40s
                revoke_on_power_state_change: true,
                is_active_console: false,
                payload: json!({ "profile_id": "old_temp" }),
            },
            awake_ns,
            boot_t0,
            true,
        )
        .expect("acquire L1");
    assert!(prev0.is_none());

    let (_, prev_l1) = lm4
        .acquire_with_deadline(
            LeaseRequest {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::ExplicitOrProfileBound,
                priority: LeasePriority::User,
                principal: auth.principal.clone(),
                session: None,
                ttl_ms: Some(200_000), // L2 expires at boot = 220s
                revoke_on_power_state_change: true,
                is_active_console: false,
                payload: json!({ "profile_id": "new_temp" }),
            },
            awake_ns,
            boot_t1,
            true,
        )
        .expect("upsert L2");
    let prev_l1 = prev_l1.expect("expected overwritten snapshot of L1");

    // S3 sleep happens before rollback: L1 is expired by boot_after_s3, L2 is still valid.
    lm4.restore_snapshot_at_dual(prev_l1, awake_ns, boot_after_s3);
    assert_eq!(
        lm4.active_count_dual(awake_ns, boot_after_s3),
        0,
        "rollback must remove failed L2 and NOT resurrect Boot-expired L1"
    );
    assert!(lm4.is_empty());
}

#[test]
fn w3_09_executor_clear_temp_profile_and_rollback_honor_boot_clock_after_s3() {
    struct S3DuringIoPort {
        clock: Arc<MockDeterministicClock>,
        s3_sleep_on_clear: AtomicBool,
        s3_sleep_on_apply: AtomicBool,
    }
    impl ActionHardwarePort for S3DuringIoPort {
        fn apply_temp_profile(&self, _profile_id: &str) -> Result<(), ActionError> {
            if self.s3_sleep_on_apply.load(Ordering::SeqCst) {
                // Advance ONLY boot clock (S3 sleep) during hardware I/O, then fail cleanly.
                self.clock.advance_boot(Duration::from_secs(90));
                return Err(ActionError::retryable(
                    ActionErrorCode::HardwareUnavailable,
                    "apply failed after S3",
                ));
            }
            Ok(())
        }
        fn clear_temp_profile(&self) -> Result<(), ActionError> {
            if self.s3_sleep_on_clear.load(Ordering::SeqCst) {
                self.clock.advance_boot(Duration::from_secs(90));
                return Err(ActionError::retryable(
                    ActionErrorCode::HardwareUnavailable,
                    "clear failed after S3",
                ));
            }
            Ok(())
        }
    }

    let store = running_store();
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");
    let clock = Arc::new(MockDeterministicClock::new(
        [0x77; 16],
        10_000_000_000,
        10_000_000_000,
        0,
    ));
    let port = Arc::new(S3DuringIoPort {
        clock: Arc::clone(&clock),
        s3_sleep_on_clear: AtomicBool::new(false),
        s3_sleep_on_apply: AtomicBool::new(false),
    });
    let exec = ActionExecutor::with_hardware_port(
        Arc::clone(&store),
        Arc::new(LeaseManager::default()),
        arbiter,
        Arc::new(CapabilityRegistry::default()),
        Arc::new(EventBus::new()),
        Arc::clone(&clock) as Arc<dyn DeterministicClock>,
        false,
        Arc::clone(&port) as Arc<dyn ActionHardwarePort>,
    );

    // 1. Acquire a 30s Boot-deadline TempProfile lease, then simulate S3 sleep (+90s boot, +0s awake).
    let r_set = exec.execute(make_env(
        101,
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "boost".to_string(),
        }),
        None,
        Some(LeaseSpec {
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(30_000),
        }),
    ));
    assert!(matches!(r_set.outcome, ActionOutcome::Applied { .. }));

    clock.advance_boot(Duration::from_secs(90));
    let r_clear = exec.execute(make_env(
        102,
        ActionPayload::Core(CoreCommand::ClearTempProfile),
        None,
        None,
    ));
    match r_clear.outcome {
        ActionOutcome::Applied { data, .. } => {
            assert_eq!(
                data["revoked_count"],
                json!(0),
                "expired Boot TempProfile lease after S3 must not be counted as revoked"
            );
        }
        other => panic!("expected Applied from ClearTempProfile, got {other:?}"),
    }

    // 2. Acquire a 30s TempProfile lease, then fail ClearTempProfile after S3 sleep during I/O:
    //    rollback must NOT resurrect the expired Boot lease.
    let r_set2 = exec.execute(make_env(
        103,
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "boost2".to_string(),
        }),
        None,
        Some(LeaseSpec {
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(30_000),
        }),
    ));
    assert!(matches!(r_set2.outcome, ActionOutcome::Applied { .. }));

    port.s3_sleep_on_clear.store(true, Ordering::SeqCst);
    let r_clear2 = exec.execute(make_env(
        104,
        ActionPayload::Core(CoreCommand::ClearTempProfile),
        None,
        None,
    ));
    assert!(matches!(r_clear2.outcome, ActionOutcome::Rejected(_)));
    assert!(
        exec.get_active_leases_dto().leases.is_empty(),
        "ClearTempProfile rollback must not resurrect Boot-expired lease after S3"
    );

    // 3. Upsert TempProfile lease (L1 30s -> L2 200s) where L2 I/O fails after S3 sleep:
    //    rollback_acquired_lease must remove L2 and NOT resurrect Boot-expired L1.
    port.s3_sleep_on_clear.store(false, Ordering::SeqCst);
    let r_l1 = exec.execute(make_env(
        105,
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "l1".to_string(),
        }),
        None,
        Some(LeaseSpec {
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(30_000),
        }),
    ));
    assert!(matches!(r_l1.outcome, ActionOutcome::Applied { .. }));

    port.s3_sleep_on_apply.store(true, Ordering::SeqCst);
    let r_l2 = exec.execute(make_env(
        106,
        ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "l2".to_string(),
        }),
        None,
        Some(LeaseSpec {
            scope: LeaseScope::ExplicitOrProfileBound,
            ttl_ms: Some(200_000),
        }),
    ));
    assert!(matches!(r_l2.outcome, ActionOutcome::Rejected(_)));
    assert!(
        exec.get_active_leases_dto().leases.is_empty(),
        "SetTempProfile upsert rollback must not resurrect Boot-expired L1 after S3"
    );
}
