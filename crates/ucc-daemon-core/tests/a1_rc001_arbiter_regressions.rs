// SPDX-License-Identifier: GPL-3.0-or-later
//! Regression tests for WP-A1-1 / A1-RC-001 (`F-02`, `F-06`):
//! - `F-02`: Atomic `(OwnershipState, p0_latch, epoch)` packing, synchronized enqueue (zero
//!   spurious `StaleEpoch` for `P0Safety` vs `engage_p0_fence`), `in_flight` published before
//!   `TASK_STARTED`, quiescence preservation when queued tasks are cancelled (`R3-1`), and
//!   `claim_ownership()` quiescence check across ALL 6 `HardwareDomain::ALL`.
//! - `F-06`: `PhysicalConflictSet` mutual exclusion across `Ec`, `HidLighting`, and `SysfsDevice`
//!   while allowing `SysfsCpu`/`Nvml`/`BleCooler` parallelism; `ports.rs` alignment with
//!   `ucc_core::execution::CommandPort` (`ArbiterCommandPort`, bounded `completed_ops` ring `R3-3`).

mod common;
use common::BoundedBarrier as Barrier;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use ucc_contracts::OwnershipState;
use ucc_core::clock::{AwakeDeadline, AwakeInstant, OpDeadline};
use ucc_core::execution::{
    AuthToken, CancelOutcome, CommandPort, DispatchReject, EffectCommand, OffloadLane, OpId,
    ResourceKey, ResourceValue,
};
use ucc_daemon_core::arbiter::{
    ArbiterError, ArbiterLimits, ArbiterPriority, DomainMask, HardwareArbiter, HardwareDomain,
    PhysicalBus, PhysicalConflictSet,
};
use ucc_daemon_core::ports::{lane_to_domain, ArbiterCommandPort, UnboundHardwarePort};

// ============================================================================
// F-02 Regressions
// ============================================================================

#[test]
fn f02_p0_latch_is_atomically_coupled_with_ownership_and_epoch() {
    let arbiter = HardwareArbiter::new(ArbiterLimits::default());
    assert!(!arbiter.p0_latch_active());
    assert_eq!(arbiter.ownership(), OwnershipState::Free);

    let e1 = arbiter.claim_ownership().expect("initial claim");
    assert_eq!(arbiter.ownership(), OwnershipState::Claimed(e1));
    assert!(!arbiter.p0_latch_active());

    let e2 = arbiter.engage_p0_fence(OwnershipState::Revoking(0));
    assert!(e2 > e1);
    assert_eq!(arbiter.ownership(), OwnershipState::Revoking(e2));
    assert!(arbiter.p0_latch_active());

    let e3 = arbiter.claim_ownership().expect("reclaim after fence");
    assert!(e3 > e2);
    assert_eq!(arbiter.ownership(), OwnershipState::Claimed(e3));
    assert!(!arbiter.p0_latch_active());
}

#[test]
fn f02_p0_safety_concurrent_with_engage_p0_fence_does_not_hit_toctou_stale_epoch() {
    // Stress concurrent `execute_sync(..., P0Safety)` against `engage_p0_fence()` while
    // `Ec` worker is idle (not backed up by old-epoch tasks). With ownership/epoch read
    // synchronized with enqueue under `ownership_tx`, a P0Safety call that enters after
    // `engage_p0_fence` gets the new epoch and executes instead of failing with StaleEpoch.
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));

    for round in 0..40 {
        let _ = arbiter.claim_ownership().expect("claim");
        let start = Arc::new(Barrier::new(2));
        let s1 = Arc::clone(&start);
        let a1 = Arc::clone(&arbiter);

        let fence_thr = thread::spawn(move || {
            s1.wait();
            a1.engage_p0_fence(OwnershipState::Fenced(0))
        });

        start.wait();
        let p0_res = arbiter.execute_sync(
            HardwareDomain::Ec,
            ArbiterPriority::P0Safety,
            None,
            Duration::from_secs(2),
            |tok| tok.issued_epoch(),
        );
        let fence_ep = fence_thr.join().expect("fence thread");

        match p0_res {
            Ok(ran_ep) => {
                // Either ran in pre-fence epoch (before fence took ownership_tx) or post-fence epoch.
                assert!(
                    ran_ep == fence_ep || ran_ep + 1 == fence_ep,
                    "round {round}: unexpected epoch {ran_ep} vs fence {fence_ep}"
                );
            }
            Err(ArbiterError::StaleEpoch {
                issued_epoch,
                current_epoch,
            }) => {
                // Only legitimately possible if P0 enqueued in epoch k and fence bumped to k+1
                // before worker popped it; NEVER allowed to see issued_epoch > current_epoch.
                assert!(
                    issued_epoch < current_epoch && current_epoch == fence_ep,
                    "round {round}: invalid StaleEpoch {issued_epoch} vs {current_epoch}"
                );
            }
            Err(other) => panic!("round {round}: unexpected P0Safety error: {other:?}"),
        }
    }
}

#[test]
fn f02_claim_ownership_rejects_in_flight_on_every_non_ec_domain() {
    // Verify F-02 Path B: `claim_ownership()` MUST check `in_flight` across ALL 6 domains
    // in `HardwareDomain::ALL`, not just `HardwareDomain::Ec`.
    for domain in HardwareDomain::ALL {
        let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let _ = arbiter.claim_ownership().expect("initial claim");

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let e_c = Arc::clone(&entered);
        let r_c = Arc::clone(&release);
        let arb_c = Arc::clone(&arbiter);

        let worker_task = thread::spawn(move || {
            arb_c.execute_sync(
                domain,
                ArbiterPriority::P2Interactive,
                None,
                Duration::from_secs(2),
                move |_tok| {
                    e_c.wait();
                    r_c.wait();
                },
            )
        });

        entered.wait();
        let fence_ep = arbiter.engage_p0_fence(OwnershipState::Fenced(0));
        let claim_res = arbiter.claim_ownership();
        assert!(
            matches!(
                claim_res,
                Err(ArbiterError::Fenced {
                    domain: d,
                    ownership: OwnershipState::Fenced(ep),
                }) if d == domain.as_str() && ep == fence_ep
            ),
            "claim_ownership must refuse while `{}` is in_flight, got: {claim_res:?}",
            domain.as_str()
        );

        release.wait();
        worker_task.join().expect("join").expect("task ok");

        // Once the in-flight task finishes, `claim_ownership()` MUST immediately succeed.
        let reclaimed = arbiter
            .claim_ownership()
            .expect("claim must succeed once domain is quiescent");
        assert!(reclaimed > fence_ep);
    }
}

#[test]
fn f02_claim_ownership_rejects_non_empty_queue_on_non_ec_domain() {
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let _ = arbiter.claim_ownership().expect("claim");

    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let e_c = Arc::clone(&entered);
    let r_c = Arc::clone(&release);
    let arb1 = Arc::clone(&arbiter);

    // Block Nvml worker with an in-flight task, then enqueue a second task behind it.
    let t1 = thread::spawn(move || {
        arb1.execute_sync(
            HardwareDomain::Nvml,
            ArbiterPriority::P1ProfileTx,
            None,
            Duration::from_secs(2),
            move |_| {
                e_c.wait();
                r_c.wait();
            },
        )
    });
    entered.wait();

    let arb2 = Arc::clone(&arbiter);
    let t2 = thread::spawn(move || {
        arb2.execute_sync(
            HardwareDomain::Nvml,
            ArbiterPriority::P2Interactive,
            None,
            Duration::from_secs(2),
            |_| (),
        )
    });
    let wait_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while arbiter.queued_count(HardwareDomain::Nvml) == 0 {
        assert!(std::time::Instant::now() < wait_deadline);
        thread::yield_now();
    }

    let _ = arbiter.engage_p0_fence(OwnershipState::Fenced(0));
    assert!(matches!(
        arbiter.claim_ownership(),
        Err(ArbiterError::Fenced { domain: "nvml", .. })
    ));

    release.wait();
    let _ = t1.join().expect("t1 join");
    let _ = t2.join().expect("t2 join");
    arbiter
        .claim_ownership()
        .expect("claim succeeds after nvml drains");
}

// ============================================================================
// F-06 Regressions: PhysicalConflictSet & CommandPort Alignment
// ============================================================================

#[test]
fn f06_physical_conflict_set_serializes_ec_hid_lighting_and_sysfs_device() {
    assert_eq!(
        PhysicalConflictSet::bus_for(HardwareDomain::Ec),
        PhysicalBus::EcAcpi
    );
    assert_eq!(
        PhysicalConflictSet::bus_for(HardwareDomain::HidLighting),
        PhysicalBus::EcAcpi
    );
    assert_eq!(
        PhysicalConflictSet::bus_for(HardwareDomain::SysfsDevice),
        PhysicalBus::EcAcpi
    );
    assert!(PhysicalConflictSet::conflicts_with(
        HardwareDomain::Ec,
        HardwareDomain::HidLighting
    ));
    assert!(PhysicalConflictSet::conflicts_with(
        HardwareDomain::Ec,
        HardwareDomain::SysfsDevice
    ));
    assert!(PhysicalConflictSet::conflicts_with(
        HardwareDomain::HidLighting,
        HardwareDomain::SysfsDevice
    ));
    assert!(!PhysicalConflictSet::conflicts_with(
        HardwareDomain::Ec,
        HardwareDomain::SysfsCpu
    ));
    assert!(DomainMask::EC_ACPI_CONFLICT.contains(HardwareDomain::Ec));
    assert!(DomainMask::EC_ACPI_CONFLICT.contains(HardwareDomain::HidLighting));
    assert!(DomainMask::EC_ACPI_CONFLICT.contains(HardwareDomain::SysfsDevice));
    assert!(HardwareDomain::Ec
        .conflict_mask()
        .intersects(HardwareDomain::HidLighting.mask()));

    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");

    let active_ec_acpi = Arc::new(AtomicUsize::new(0));
    let max_overlap = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::new();
    for domain in [
        HardwareDomain::Ec,
        HardwareDomain::HidLighting,
        HardwareDomain::SysfsDevice,
    ] {
        for _ in 0..8 {
            let a = Arc::clone(&arbiter);
            let act = Arc::clone(&active_ec_acpi);
            let max_ov = Arc::clone(&max_overlap);
            handles.push(thread::spawn(move || {
                a.execute_sync(
                    domain,
                    ArbiterPriority::P2Interactive,
                    None,
                    Duration::from_secs(5),
                    move |_tok| {
                        let now = act.fetch_add(1, Ordering::SeqCst) + 1;
                        max_ov.fetch_max(now, Ordering::SeqCst);
                        thread::sleep(Duration::from_millis(2));
                        act.fetch_sub(1, Ordering::SeqCst);
                    },
                )
                .expect("conflict-serialized task succeeds");
            }));
        }
    }
    for h in handles {
        h.join().expect("join");
    }
    assert_eq!(
        max_overlap.load(Ordering::SeqCst),
        1,
        "Ec, HidLighting, and SysfsDevice MUST NEVER overlap on PhysicalBus::EcAcpi"
    );
}

#[test]
fn f06_non_conflicting_domains_execute_in_parallel() {
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("claim");

    // Ec (EcAcpi) and SysfsCpu (CpuSysfs) are on disjoint physical buses and must rendezvous.
    let rendezvous = Arc::new(Barrier::new(2));
    let r1 = Arc::clone(&rendezvous);
    let r2 = Arc::clone(&rendezvous);
    let a1 = Arc::clone(&arbiter);
    let a2 = Arc::clone(&arbiter);

    let t1 = thread::spawn(move || {
        a1.execute_sync(
            HardwareDomain::Ec,
            ArbiterPriority::P2Interactive,
            None,
            Duration::from_secs(2),
            move |_| {
                r1.wait();
            },
        )
    });
    let t2 = thread::spawn(move || {
        a2.execute_sync(
            HardwareDomain::SysfsCpu,
            ArbiterPriority::P2Interactive,
            None,
            Duration::from_secs(2),
            move |_| {
                r2.wait();
            },
        )
    });

    t1.join().expect("t1").expect("ec task ok");
    t2.join().expect("t2").expect("sysfs_cpu task ok");
}

#[test]
fn f06_arbiter_command_port_aligns_with_ucc_core_command_port() {
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let epoch = arbiter.claim_ownership().expect("claim");

    let called = Arc::new(AtomicBool::new(false));
    let called_c = Arc::clone(&called);
    let port = ArbiterCommandPort::new(Arc::clone(&arbiter), Duration::from_secs(2), move |cmd| {
        assert_eq!(cmd.op_id, OpId(42));
        called_c.store(true, Ordering::SeqCst);
        Ok(())
    });

    assert_eq!(lane_to_domain(OffloadLane::Profile), HardwareDomain::Ec);
    assert_eq!(
        lane_to_domain(OffloadLane::Lighting),
        HardwareDomain::HidLighting
    );
    assert_eq!(
        lane_to_domain(OffloadLane::Charging),
        HardwareDomain::SysfsDevice
    );

    let cmd = EffectCommand {
        op_id: OpId(42),
        lane: OffloadLane::Profile,
        resource: ResourceKey::new("ec.tdp"),
        target: ResourceValue::U64(45),
        deadline: OpDeadline::Awake(AwakeDeadline(AwakeInstant::from_nanos(1_000))),
    };

    // Stale generation is rejected fail-closed.
    let stale_err = port.dispatch(
        cmd.clone(),
        AuthToken {
            principal: "uid:1000".into(),
            generation: epoch + 10,
        },
    );
    assert!(matches!(
        stale_err,
        Err(DispatchReject::StaleGeneration { .. })
    ));
    assert!(!called.load(Ordering::SeqCst));

    // Valid generation executes through HardwareArbiter and returns OpReceipt.
    let receipt = port
        .dispatch(
            cmd.clone(),
            AuthToken {
                principal: "uid:1000".into(),
                generation: epoch,
            },
        )
        .expect("dispatch ok");
    assert_eq!(receipt.op_id, OpId(42));
    assert_eq!(receipt.owner_generation, epoch);
    assert!(called.load(Ordering::SeqCst));
    assert_eq!(port.cancel(OpId(42)), CancelOutcome::AlreadyCompleted);
    assert_eq!(port.cancel(OpId(999)), CancelOutcome::NotFound);

    // UnboundHardwarePort also implements CommandPort fail-closed.
    let unbound = UnboundHardwarePort;
    assert_eq!(
        unbound.dispatch(
            cmd,
            AuthToken {
                principal: "uid:1000".into(),
                generation: epoch,
            }
        ),
        Err(DispatchReject::Unauthorized)
    );
    assert_eq!(unbound.cancel(OpId(42)), CancelOutcome::NotFound);
}

#[test]
fn r3_1_cancelling_queued_task_does_not_clear_in_flight_of_active_task() {
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    arbiter.claim_ownership().expect("initial claim");

    let dom = HardwareDomain::SysfsCpu;
    let t1_entered = Arc::new(Barrier::new(2));
    let t1_release = Arc::new(Barrier::new(2));

    // T1: active task executing on the domain worker (`in_flight == true`).
    let a1 = Arc::clone(&arbiter);
    let e1 = Arc::clone(&t1_entered);
    let r1 = Arc::clone(&t1_release);
    let t1 = thread::spawn(move || {
        a1.execute_sync(
            dom,
            ArbiterPriority::P2Interactive,
            None,
            Duration::from_secs(5),
            move |_| {
                e1.wait();
                r1.wait();
            },
        )
    });
    t1_entered.wait();

    // T2: queued behind T1 with coalesce key "k".
    let a2 = Arc::clone(&arbiter);
    let t2 = thread::spawn(move || {
        a2.execute_sync(
            dom,
            ArbiterPriority::P2Interactive,
            Some("k".to_string()),
            Duration::from_secs(5),
            |_| (),
        )
    });
    let wait_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while arbiter.queued_count(dom) < 1 {
        assert!(
            std::time::Instant::now() < wait_deadline,
            "timed out waiting for T2 to enqueue"
        );
        thread::yield_now();
    }

    // T3: coalesces T2 (invoking `old.cancel(...)` on the caller thread while T1 is active),
    // then times out while still TASK_PENDING so it prunes itself cleanly from the queue
    // (leaving `queued_count(dom) == 0` while T1 is still executing).
    let t3_res = arbiter.execute_sync(
        dom,
        ArbiterPriority::P2Interactive,
        Some("k".to_string()),
        Duration::from_millis(20),
        |_| (),
    );
    assert!(
        matches!(t3_res, Err(ArbiterError::TimedOut { .. })),
        "expected T3 to time out while pending behind T1, got {t3_res:?}"
    );
    let t2_res = t2.join().expect("join t2");
    assert!(
        matches!(t2_res, Err(ArbiterError::Coalesced { .. })),
        "expected T2 to be coalesced, got {t2_res:?}"
    );
    assert_eq!(arbiter.queued_count(dom), 0, "queue must be empty");

    // Engage P0 fence and attempt `claim_ownership()` while T1 is STILL active.
    // Because `queued_count == 0`, only `exec.in_flight` blocks `claim_ownership()`;
    // T2's `cancel()` MUST NOT have cleared `in_flight`.
    let _ = arbiter.engage_p0_fence(OwnershipState::Fenced(0));
    let claim_err = arbiter.claim_ownership();
    assert!(
        matches!(
            claim_err,
            Err(ArbiterError::Fenced {
                domain: "sysfs_cpu",
                ..
            })
        ),
        "claim_ownership() MUST reject while T1 is still active, got {claim_err:?}"
    );

    // Release T1 and verify `claim_ownership()` succeeds once T1 completes.
    t1_release.wait();
    t1.join().expect("join t1").expect("t1 ok");
    arbiter
        .claim_ownership()
        .expect("claim_ownership succeeds after T1 completes");
}

#[test]
fn r3_3_arbiter_command_port_completed_ops_is_bounded_ring_buffer() {
    let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
    let epoch = arbiter.claim_ownership().expect("claim");
    let port = ArbiterCommandPort::new(Arc::clone(&arbiter), Duration::from_secs(2), |_| Ok(()));

    let cap = ArbiterCommandPort::MAX_COMPLETED_OPS;
    let extra = 8usize;
    let total = cap + extra;
    let auth = AuthToken {
        principal: "uid:1000".into(),
        generation: epoch,
    };

    for i in 1..=(total as u64) {
        let cmd = EffectCommand {
            op_id: OpId(i),
            lane: OffloadLane::Read,
            resource: ResourceKey::new("sysfs.probe"),
            target: ResourceValue::U64(i),
            deadline: OpDeadline::Awake(AwakeDeadline(AwakeInstant::from_nanos(1_000))),
        };
        let receipt = port.dispatch(cmd, auth.clone()).expect("dispatch ok");
        assert_eq!(receipt.op_id, OpId(i));
    }

    // Oldest `extra` OpIds must have been evicted from the bounded ring buffer.
    for i in 1..=(extra as u64) {
        assert_eq!(
            port.cancel(OpId(i)),
            CancelOutcome::NotFound,
            "OpId({i}) should have been evicted"
        );
    }
    // Newest `cap` OpIds must still be retained.
    assert_eq!(
        port.cancel(OpId((extra + 1) as u64)),
        CancelOutcome::AlreadyCompleted
    );
    assert_eq!(
        port.cancel(OpId(total as u64)),
        CancelOutcome::AlreadyCompleted
    );
}

#[test]
fn l2_p2_arbiter_command_port_fails_closed_on_panic_and_timeout() {
    // 1. Handler panic must fail closed with RuntimeShuttingDown (never Ok(OpReceipt)).
    {
        let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let epoch = arbiter.claim_ownership().expect("claim");
        let port = ArbiterCommandPort::new(Arc::clone(&arbiter), Duration::from_secs(2), |_| {
            panic!("simulated handler panic");
        });
        let auth = AuthToken {
            principal: "uid:1000".into(),
            generation: epoch,
        };
        let cmd = EffectCommand {
            op_id: OpId(901),
            lane: OffloadLane::Display,
            resource: ResourceKey::new("display.probe"),
            target: ResourceValue::U64(1),
            deadline: OpDeadline::Awake(AwakeDeadline(AwakeInstant::from_nanos(1_000))),
        };
        let res = port.dispatch(cmd, auth);
        assert!(
            matches!(res, Err(DispatchReject::RuntimeShuttingDown)),
            "TaskPanicked must fail closed with RuntimeShuttingDown, got {res:?}"
        );
        arbiter.shutdown_workers();
    }

    // 2. Post-start timeout poisons domain and must fail closed with RuntimeShuttingDown.
    {
        let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let epoch = arbiter.claim_ownership().expect("claim");
        let auth = AuthToken {
            principal: "uid:1000".into(),
            generation: epoch,
        };
        // Warm up the SysfsDevice worker thread so dispatch enters the handler deterministically.
        arbiter
            .execute_sync(
                HardwareDomain::SysfsDevice,
                ArbiterPriority::P2Interactive,
                None,
                Duration::from_secs(2),
                |_| {},
            )
            .expect("warmup");

        let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let release_guard = common::CondvarReleaseGuard(Arc::clone(&release));
        let rel_bg = Arc::clone(&release);
        let port = ArbiterCommandPort::new(
            Arc::clone(&arbiter),
            Duration::from_millis(250),
            move |_| {
                let (lock, cv) = &*rel_bg;
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !*done {
                    let rem = deadline.saturating_duration_since(std::time::Instant::now());
                    if rem.is_zero() {
                        break;
                    }
                    let (next, _) = cv
                        .wait_timeout(done, rem)
                        .unwrap_or_else(|e| e.into_inner());
                    done = next;
                }
                Ok(())
            },
        );
        let cmd = EffectCommand {
            op_id: OpId(902),
            lane: OffloadLane::Display,
            resource: ResourceKey::new("display.probe"),
            target: ResourceValue::U64(2),
            deadline: OpDeadline::Awake(AwakeDeadline(AwakeInstant::from_nanos(1_000))),
        };
        let res = port.dispatch(cmd, auth);
        release_guard.release();
        assert!(
            matches!(res, Err(DispatchReject::RuntimeShuttingDown)),
            "post-start TimedOut poisoning domain must fail closed, got {res:?}"
        );
        assert_eq!(
            arbiter.domain_health(HardwareDomain::SysfsDevice),
            ucc_daemon_core::HardwareHealth::Poisoned
        );
        arbiter.shutdown_workers();
    }

    // 3. Pre-start timeout (worker busy with another task) aborts TASK_PENDING without
    //    poisoning the domain and fails closed with DispatchReject::Backpressure.
    {
        let arbiter = Arc::new(HardwareArbiter::new(ArbiterLimits::default()));
        let epoch = arbiter.claim_ownership().expect("claim");
        let started = Arc::new(Barrier::new(2));
        let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let release_guard = common::CondvarReleaseGuard(Arc::clone(&release));
        let s_bg = Arc::clone(&started);
        let r_bg = Arc::clone(&release);
        let arb_bg = Arc::clone(&arbiter);
        let blocker = std::thread::spawn(move || {
            let _ = arb_bg.execute_sync(
                HardwareDomain::SysfsDevice,
                ArbiterPriority::P2Interactive,
                None,
                Duration::from_secs(5),
                move |_| {
                    s_bg.wait();
                    let (lock, cv) = &*r_bg;
                    let deadline = std::time::Instant::now() + Duration::from_secs(10);
                    let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while !*done {
                        let rem = deadline.saturating_duration_since(std::time::Instant::now());
                        if rem.is_zero() {
                            break;
                        }
                        let (next, _) = cv
                            .wait_timeout(done, rem)
                            .unwrap_or_else(|e| e.into_inner());
                        done = next;
                    }
                },
            );
        });
        started.wait();

        let port =
            ArbiterCommandPort::new(Arc::clone(&arbiter), Duration::from_millis(30), |_| Ok(()));
        let auth = AuthToken {
            principal: "uid:1000".into(),
            generation: epoch,
        };
        let cmd = EffectCommand {
            op_id: OpId(903),
            lane: OffloadLane::Display,
            resource: ResourceKey::new("display.probe"),
            target: ResourceValue::U64(3),
            deadline: OpDeadline::Awake(AwakeDeadline(AwakeInstant::from_nanos(1_000))),
        };
        let res = port.dispatch(cmd, auth);
        release_guard.release();
        blocker.join().expect("blocker");
        assert!(
            matches!(
                res,
                Err(DispatchReject::Backpressure {
                    lane: OffloadLane::Display,
                    ..
                })
            ),
            "pre-start TimedOut must fail closed with Backpressure, got {res:?}"
        );
        assert_ne!(
            arbiter.domain_health(HardwareDomain::SysfsDevice),
            ucc_daemon_core::HardwareHealth::Poisoned,
            "pre-start TimedOut must not poison the domain"
        );
        arbiter.shutdown_workers();
    }
}
