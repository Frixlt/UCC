// SPDX-License-Identifier: GPL-3.0-or-later

//! Cross-crate contract & regression tests for UCC v1.1 (`C01`, `C02`, `C03`, `C04`, `C08`).
//!
//! Verifies:
//! 1. `C08` — Three-axis deterministic time model (`ucc_core::clock`):
//!    `AwakeInstant`, `BootInstant`, `BootTimestamp` reboot expiry on `boot_id` mismatch,
//!    `OpDeadline::{Awake, Boot, Calendar}`, `DeterministicClock` / `MockDeterministicClock`.
//! 2. `C01`, `C02`, `C04` — Closed 11-state `WriteState` transition graph, strict prohibition
//!    of illegal transitions, `compute_tx_outcome` never returning `TxOutcome::RolledBack`
//!    on `OutcomeUnknown` or `CompensationConflict`, `CasOutcome`, `CommandPort` fencing,
//!    and `LifecycleState`/`OwnershipState`/`HealthState`/`ThermalState` contracts.
//! 3. `C03` — `LiveUccdBackend` / `GetDriverHealthJSON` on `MockPlatformBackend` returning
//!    valid diagnostic JSON while preserving the existing schema.
//! 4. `C08` — `ucc_hardware::MockClock` deterministic time integration with `LiveUccdBackend`
//!    without depending on wall `Instant::now()`.

use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ucc_config::ConfigManager;
use ucc_core::clock::{
    parse_boot_id_uuid, AwakeDeadline, AwakeInstant, BootInstant, BootTimestamp, CalendarDeadline,
    CalendarTimestamp, DeterministicClock, MockDeterministicClock, OpDeadline,
};
use ucc_core::execution::{
    compute_tx_outcome, AuthToken, CancelOutcome, CasOutcome, CommandPort, DispatchReject,
    EffectCommand, HealthState, JournalEntry, LifecycleState, OffloadLane, OpId, OpReceipt,
    OwnershipState, ResourceKey, ResourceValue, ThermalState, TxOutcome, WriteState,
};
use ucc_dbus::UccdBackend;
use ucc_hardware::{
    default_process_runner, Clock, DeviceCapabilities, DeviceVendor, MockClock,
    MockPlatformBackend, MockSysfs, PlatformBackendKind, PlatformCapabilities,
    PowerDeviceController, TelemetryConfig,
};
use ucc_lighting::{KeyboardCapabilities, LightbarCapabilities, MockLightingTransport};
use uccd::{LidPolicyConfig, LiveUccdBackend, UccdDependencies};

// ============================================================================
// Helpers
// ============================================================================

fn uniwill_mock_caps() -> PlatformCapabilities {
    PlatformCapabilities {
        backend: PlatformBackendKind::Mock,
        device: DeviceCapabilities {
            vendor: DeviceVendor::Uniwill,
            number_of_fans: 2,
            fans_min_speed: 20,
            fans_off_available: true,
            fan_control: true,
            tdp_control: true,
            charging_thresholds: true,
            webcam_switch: true,
            ..Default::default()
        },
        tdp_channels: 3,
        perf_profiles_available: 3,
    }
}

fn build_mock_backend(
    tmp: &Path,
    clock: Option<Arc<MockClock>>,
) -> (
    Arc<LiveUccdBackend>,
    Arc<MockPlatformBackend>,
    Arc<MockSysfs>,
) {
    let sysfs = Arc::new(MockSysfs::new());
    sysfs.set_file(
        tmp.join("proc/sys/kernel/osrelease"),
        "6.12.0-v1.1-contract-test\n",
    );
    sysfs.set_file(
        tmp.join("sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq"),
        "3200000",
    );
    sysfs.set_file(tmp.join("sys/devices/system/cpu/present"), "0-1");
    sysfs.set_file(tmp.join("sys/class/hwmon/hwmon0/name"), "coretemp");
    sysfs.set_file(tmp.join("sys/class/hwmon/hwmon0/temp1_input"), "52000");
    sysfs.set_file(tmp.join("sys/class/power_supply/AC/type"), "Mains");
    sysfs.set_file(tmp.join("sys/class/power_supply/AC/online"), "1");

    let platform = Arc::new(MockPlatformBackend::new(uniwill_mock_caps()));
    platform.set_fan_temp(0, 52);
    platform.set_fan_temp(1, 48);
    platform.set_fan_speed(0, 35);
    platform.set_fan_speed(1, 30);
    platform.set_tdp_limits(0, (15, 90));
    platform.set_tdp_limits(1, (20, 120));
    platform.set_tdp_limits(2, (25, 140));

    let lighting = Arc::new(MockLightingTransport::new());
    lighting.set_keyboard_caps(Some(KeyboardCapabilities {
        zones: 1,
        max_brightness: 255,
        max_red: 255,
        max_green: 255,
        max_blue: 255,
        led_ids: vec![0],
    }));
    lighting.set_lightbar_caps(Some(LightbarCapabilities {
        zones: 4,
        max_brightness: 255,
    }));

    let mut backend = LiveUccdBackend::new(UccdDependencies {
        device_name: "Contract Test Uniwill".into(),
        platform: platform.clone(),
        sysfs: sysfs.clone(),
        lighting_transport: lighting,
        config_manager: ConfigManager::with_custom_path(tmp.join("settings.json")),
        sys_root: tmp.to_path_buf(),
        telemetry_config: TelemetryConfig {
            sys_root: tmp.to_path_buf(),
            ..Default::default()
        },
        power_devices: PowerDeviceController::new(
            tmp.join("sys"),
            tmp.join("proc"),
            default_process_runner(),
            tmp.join("bin"),
        ),
        lid_policy: LidPolicyConfig::default(),
    });
    if let Some(clk) = clock {
        backend = backend.with_clock(clk);
    }

    (Arc::new(backend), platform, sysfs)
}

fn make_journal_entry(id: u64, state: WriteState) -> JournalEntry {
    JournalEntry {
        op_id: OpId(id),
        resource: ResourceKey::new(format!("ec.resource.{id}")),
        expected_resource_rev: 1,
        baseline_value: ResourceValue::U64(40),
        target_value: ResourceValue::U64(75),
        state,
    }
}

// ============================================================================
// 1. C08: Three-axis deterministic clock & reboot-safe deadlines (ucc_core::clock)
// ============================================================================

#[test]
fn c08_awake_and_boot_instants_arithmetic_and_saturation() {
    let a0 = AwakeInstant::from_nanos(1_000);
    let a1 = AwakeInstant::from_millis(5);
    assert_eq!(a0.as_nanos(), 1_000);
    assert_eq!(a1.as_nanos(), 5_000_000);
    assert!(a0 < a1);
    assert_eq!(
        a1.saturating_duration_since(a0),
        Duration::from_nanos(4_999_000)
    );
    assert_eq!(a0.saturating_duration_since(a1), Duration::ZERO);
    assert_eq!(
        a0.checked_add(Duration::from_millis(1)),
        Some(AwakeInstant::from_nanos(1_001_000))
    );
    assert_eq!(
        AwakeInstant::from_nanos(u64::MAX).checked_add(Duration::from_nanos(1)),
        None
    );

    let b0 = BootInstant::from_nanos(2_500);
    let b1 = BootInstant::from_millis(10);
    assert_eq!(b0.as_nanos(), 2_500);
    assert_eq!(b1.as_nanos(), 10_000_000);
    assert_eq!(
        b1.saturating_duration_since(b0),
        Duration::from_nanos(9_997_500)
    );
    assert_eq!(b0.saturating_duration_since(b1), Duration::ZERO);
    assert_eq!(
        b0.checked_add(Duration::from_nanos(500)),
        Some(BootInstant::from_nanos(3_000))
    );
    assert_eq!(
        BootInstant::from_nanos(u64::MAX).checked_add(Duration::from_nanos(1)),
        None
    );
}

#[test]
fn c08_boot_timestamp_expires_immediately_on_boot_id_change() {
    let boot_before_reboot =
        parse_boot_id_uuid("01234567-89ab-cdef-fedc-ba9876543210").expect("valid UUID");
    let boot_after_reboot =
        parse_boot_id_uuid("fedcba98-7654-3210-0123-456789abcdef").expect("valid UUID");
    assert_ne!(boot_before_reboot, boot_after_reboot);

    // Far-future deadline in the old boot incarnation.
    let deadline = BootTimestamp::new(boot_before_reboot, u64::MAX - 1);
    assert_eq!(
        deadline.boot_instant(),
        BootInstant::from_nanos(u64::MAX - 1)
    );

    // Same boot_id: active while boot_ns < deadline, expired at/after deadline.
    assert!(!deadline.is_expired_relative_to(BootTimestamp::new(boot_before_reboot, 1_000)));
    assert!(deadline.is_expired_relative_to(BootTimestamp::new(boot_before_reboot, u64::MAX - 1)));
    assert!(deadline.is_expired_relative_to(BootTimestamp::new(boot_before_reboot, u64::MAX)));

    // Reboot protection (B-3): any mismatch in boot_id expires immediately, even at boot_ns = 0.
    assert!(deadline.is_expired_relative_to(BootTimestamp::new(boot_after_reboot, 0)));
    assert!(deadline.is_expired_relative_to(BootTimestamp::new(boot_after_reboot, 1)));
}

#[test]
fn c08_op_deadline_axes_and_mock_deterministic_clock_suspend_and_reboot() {
    let boot_id_1 = [0x11; 16];
    let boot_id_2 = [0x22; 16];
    let cal_t0 = CalendarTimestamp::from_nanos(1_735_689_600_000_000_000);
    let clock = MockDeterministicClock::new(boot_id_1, 10_000_000, 10_000_000, cal_t0.as_nanos());

    let awake_dl = OpDeadline::Awake(AwakeDeadline(AwakeInstant::from_millis(50)));
    let boot_dl = OpDeadline::Boot(BootTimestamp::new(boot_id_1, 50_000_000));
    let cal_dl = OpDeadline::Calendar(CalendarDeadline(CalendarTimestamp::from_nanos(
        cal_t0.as_nanos() + 1_000_000_000,
    )));

    // Initially none of the three deadlines are expired.
    assert!(!awake_dl.is_expired(clock.awake_now(), clock.boot_now(), clock.calendar_now()));
    assert!(!boot_dl.is_expired(clock.awake_now(), clock.boot_now(), clock.calendar_now()));
    assert!(!cal_dl.is_expired(clock.awake_now(), clock.boot_now(), clock.calendar_now()));

    // Simulate S3 suspend (100ms): Boot advances, Awake pauses.
    // Boot deadline expires across suspend while Awake deadline remains active.
    clock.advance_boot(Duration::from_millis(100));
    assert!(!awake_dl.is_expired(clock.awake_now(), clock.boot_now(), clock.calendar_now()));
    assert!(boot_dl.is_expired(clock.awake_now(), clock.boot_now(), clock.calendar_now()));
    assert!(!cal_dl.is_expired(clock.awake_now(), clock.boot_now(), clock.calendar_now()));

    // Simulate NTP jump forward on Calendar axis: Calendar expires, Awake stays unaffected.
    clock.set_calendar(CalendarTimestamp::from_nanos(
        cal_t0.as_nanos() + 2_000_000_000,
    ));
    assert!(cal_dl.is_expired(clock.awake_now(), clock.boot_now(), clock.calendar_now()));
    assert!(!awake_dl.is_expired(clock.awake_now(), clock.boot_now(), clock.calendar_now()));

    // Advance Awake axis past its 50ms deadline.
    clock.advance_awake(Duration::from_millis(40));
    assert!(awake_dl.is_expired(clock.awake_now(), clock.boot_now(), clock.calendar_now()));

    // Issue a long Boot lease on boot_id_1, then simulate reboot via set_boot_id(boot_id_2).
    let long_lease = OpDeadline::Boot(BootTimestamp::new(boot_id_1, 9_999_999_999));
    assert!(!long_lease.is_expired(clock.awake_now(), clock.boot_now(), clock.calendar_now()));
    clock.set_boot_id(boot_id_2);
    assert!(long_lease.is_expired(clock.awake_now(), clock.boot_now(), clock.calendar_now()));

    // Verify wire/journal serialization round-trip for all OpDeadline variants.
    for dl in [awake_dl, boot_dl, cal_dl] {
        let encoded = serde_json::to_string(&dl).expect("serialize OpDeadline");
        let decoded: OpDeadline = serde_json::from_str(&encoded).expect("deserialize OpDeadline");
        assert_eq!(decoded, dl);
    }
}

// ============================================================================
// 2. C01, C02, C04: WriteState closure, TxOutcome safety, and CommandPort fencing
// ============================================================================

#[test]
fn c04_write_state_all_11_variants_and_transition_closure() {
    assert_eq!(
        WriteState::ALL.len(),
        11,
        "C04 requires exactly 11 closed WriteState variants"
    );
    let unique: HashSet<WriteState> = WriteState::ALL.iter().copied().collect();
    assert_eq!(
        unique.len(),
        11,
        "WriteState::ALL must contain 11 distinct states"
    );

    let allowed_graph: &[(WriteState, &[WriteState])] = &[
        (
            WriteState::NotStarted,
            &[
                WriteState::Dispatched,
                WriteState::ConfirmedNotApplied,
                WriteState::Superseded,
            ],
        ),
        (
            WriteState::Dispatched,
            &[
                WriteState::ConfirmedApplied,
                WriteState::ConfirmedNotApplied,
                WriteState::OutcomeUnknown,
            ],
        ),
        (
            WriteState::ConfirmedApplied,
            &[WriteState::CompensationPending, WriteState::Superseded],
        ),
        (WriteState::ConfirmedNotApplied, &[]),
        (
            WriteState::OutcomeUnknown,
            &[WriteState::CompensationPending, WriteState::Superseded],
        ),
        (WriteState::Superseded, &[]),
        (
            WriteState::CompensationPending,
            &[
                WriteState::Compensated,
                WriteState::CompensationUnknown,
                WriteState::CompensationFailed,
                WriteState::CompensationConflict,
            ],
        ),
        (WriteState::Compensated, &[]),
        (WriteState::CompensationUnknown, &[]),
        (WriteState::CompensationFailed, &[]),
        (WriteState::CompensationConflict, &[]),
    ];

    assert_eq!(allowed_graph.len(), WriteState::ALL.len());

    // Exhaustively validate all 121 (from, to) transitions and terminal flags.
    for &(from, allowed_next) in allowed_graph {
        assert_eq!(
            from.is_terminal(),
            allowed_next.is_empty(),
            "terminal classification mismatch for {from:?}"
        );
        // Self-transitions are strictly forbidden for every state.
        assert!(
            !from.can_transition_to(from),
            "self-transition must be forbidden for {from:?}"
        );

        for &to in &WriteState::ALL {
            let expected = allowed_next.contains(&to);
            assert_eq!(
                from.can_transition_to(to),
                expected,
                "transition closure violation for {from:?} -> {to:?}"
            );
        }
    }

    // Spot-check critical illegal transitions explicitly.
    assert!(!WriteState::NotStarted.can_transition_to(WriteState::ConfirmedApplied));
    assert!(!WriteState::NotStarted.can_transition_to(WriteState::Compensated));
    assert!(!WriteState::ConfirmedApplied.can_transition_to(WriteState::Compensated));
    assert!(!WriteState::OutcomeUnknown.can_transition_to(WriteState::ConfirmedNotApplied));
    assert!(!WriteState::CompensationConflict.can_transition_to(WriteState::CompensationPending));
    assert!(!WriteState::Superseded.can_transition_to(WriteState::CompensationPending));
}

#[test]
fn c04_compute_tx_outcome_never_returns_rolled_back_on_unknown_or_conflict() {
    // Empty and fully applied transactions commit cleanly.
    assert_eq!(compute_tx_outcome(&[]), TxOutcome::Committed);
    assert_eq!(
        compute_tx_outcome(&[
            make_journal_entry(1, WriteState::ConfirmedApplied),
            make_journal_entry(2, WriteState::ConfirmedApplied),
        ]),
        TxOutcome::Committed
    );

    // Clean rollback requires every entry to be NotStarted, ConfirmedNotApplied, Superseded, or Compensated.
    let clean_rollback = [
        make_journal_entry(1, WriteState::Compensated),
        make_journal_entry(2, WriteState::ConfirmedNotApplied),
        make_journal_entry(3, WriteState::NotStarted),
        make_journal_entry(4, WriteState::Superseded),
    ];
    assert_eq!(compute_tx_outcome(&clean_rollback), TxOutcome::RolledBack);

    // Core P0-01 / C04 safety invariant: OutcomeUnknown and CompensationConflict (and every
    // other unresolved/uncompensated state) MUST NEVER yield TxOutcome::RolledBack.
    let non_rollback_cases = [
        (WriteState::OutcomeUnknown, TxOutcome::Unknown),
        (WriteState::CompensationUnknown, TxOutcome::Unknown),
        (WriteState::Dispatched, TxOutcome::Unknown),
        (WriteState::CompensationPending, TxOutcome::Unknown),
        (
            WriteState::CompensationConflict,
            TxOutcome::PartiallyApplied,
        ),
        (WriteState::CompensationFailed, TxOutcome::PartiallyApplied),
        (WriteState::ConfirmedApplied, TxOutcome::PartiallyApplied),
    ];

    for (state, expected) in non_rollback_cases {
        assert!(!state.allows_rolled_back_outcome());

        // Single-entry journal.
        let single = [make_journal_entry(1, state)];
        let single_outcome = compute_tx_outcome(&single);
        assert_ne!(
            single_outcome,
            TxOutcome::RolledBack,
            "single {state:?} entry must never report RolledBack"
        );
        if state != WriteState::ConfirmedApplied {
            assert_eq!(single_outcome, expected, "unexpected outcome for {state:?}");
        }

        // Mixed with cleanly compensated / not-applied siblings.
        let mixed = [
            make_journal_entry(1, WriteState::Compensated),
            make_journal_entry(2, state),
            make_journal_entry(3, WriteState::ConfirmedNotApplied),
            make_journal_entry(4, WriteState::Superseded),
        ];
        let mixed_outcome = compute_tx_outcome(&mixed);
        assert_ne!(
            mixed_outcome,
            TxOutcome::RolledBack,
            "mixed journal containing {state:?} must never report RolledBack"
        );
        assert_eq!(mixed_outcome, expected, "wrong mixed outcome for {state:?}");
    }

    // Unknown dominates CompensationConflict and CompensationFailed.
    let unknown_plus_conflict = [
        make_journal_entry(1, WriteState::CompensationConflict),
        make_journal_entry(2, WriteState::OutcomeUnknown),
        make_journal_entry(3, WriteState::CompensationFailed),
    ];
    assert_eq!(
        compute_tx_outcome(&unknown_plus_conflict),
        TxOutcome::Unknown
    );

    // CasOutcome variants preserve observed values and revisions.
    let conflict = CasOutcome::Conflict {
        observed: ResourceValue::U64(99),
    };
    let stale = CasOutcome::StaleRev { actual_rev: 12 };
    let failed = CasOutcome::Failed("ec readback timeout".to_string());
    assert_ne!(CasOutcome::Swapped, CasOutcome::AlreadyBaseline);
    assert!(matches!(
        conflict,
        CasOutcome::Conflict {
            observed: ResourceValue::U64(99)
        }
    ));
    assert!(matches!(stale, CasOutcome::StaleRev { actual_rev: 12 }));
    assert!(matches!(failed, CasOutcome::Failed(_)));
}

#[test]
fn c01_c02_command_port_fencing_and_domain_states() {
    struct MockFencedPort {
        state: Mutex<PortState>,
    }

    struct PortState {
        lifecycle: LifecycleState,
        ownership: OwnershipState,
        health: HealthState,
        thermal: ThermalState,
        lane_limit: usize,
        queued: HashMap<OpId, EffectCommand>,
    }

    impl CommandPort for MockFencedPort {
        fn dispatch(
            &self,
            cmd: EffectCommand,
            auth: AuthToken,
        ) -> Result<OpReceipt, DispatchReject> {
            let mut st = self.state.lock().unwrap();
            match st.lifecycle {
                LifecycleState::Suspending | LifecycleState::Suspended => {
                    return Err(DispatchReject::Suspending);
                }
                LifecycleState::Resuming => return Err(DispatchReject::Resuming),
                LifecycleState::ShuttingDown | LifecycleState::Stopped => {
                    return Err(DispatchReject::RuntimeShuttingDown);
                }
                LifecycleState::Starting | LifecycleState::Running => {}
            }

            if auth.principal.is_empty() {
                return Err(DispatchReject::Unauthorized);
            }

            let Some(expected_gen) = st.ownership.generation() else {
                return Err(DispatchReject::Unauthorized);
            };
            if auth.generation != expected_gen {
                return Err(DispatchReject::StaleGeneration {
                    expected: expected_gen,
                    actual: auth.generation,
                });
            }

            if st.queued.len() >= st.lane_limit {
                return Err(DispatchReject::Backpressure {
                    lane: cmd.lane,
                    limit: st.lane_limit,
                });
            }

            let receipt = OpReceipt {
                op_id: cmd.op_id,
                owner_generation: expected_gen,
                deadline: cmd.deadline,
            };
            st.queued.insert(cmd.op_id, cmd);
            Ok(receipt)
        }

        fn cancel(&self, op_id: OpId) -> CancelOutcome {
            let mut st = self.state.lock().unwrap();
            if st.queued.remove(&op_id).is_some() {
                CancelOutcome::CancelledBeforeStart
            } else {
                CancelOutcome::NotFound
            }
        }
    }

    let port = MockFencedPort {
        state: Mutex::new(PortState {
            lifecycle: LifecycleState::Running,
            ownership: OwnershipState::Claimed(3),
            health: HealthState::Ready,
            thermal: ThermalState::AutoVerified,
            lane_limit: 1,
            queued: HashMap::new(),
        }),
    };

    let cmd1 = EffectCommand {
        op_id: OpId(101),
        lane: OffloadLane::Profile,
        resource: ResourceKey::new("ec.tdp.pl1"),
        target: ResourceValue::U64(65),
        deadline: OpDeadline::Awake(AwakeDeadline(AwakeInstant::from_millis(500))),
    };
    let valid_auth = AuthToken {
        principal: "uccd-profile-tx".to_string(),
        generation: 3,
    };

    // Stale generation is fenced (C01).
    assert_eq!(
        port.dispatch(
            cmd1.clone(),
            AuthToken {
                principal: "uccd-old".to_string(),
                generation: 2,
            },
        ),
        Err(DispatchReject::StaleGeneration {
            expected: 3,
            actual: 2,
        })
    );

    // Valid dispatch issues an OpReceipt.
    let receipt = port
        .dispatch(cmd1.clone(), valid_auth.clone())
        .expect("valid dispatch must succeed");
    assert_eq!(receipt.op_id, OpId(101));
    assert_eq!(receipt.owner_generation, 3);
    assert_eq!(receipt.deadline, cmd1.deadline);

    // Lane backpressure when queue is full.
    let cmd2 = EffectCommand {
        op_id: OpId(102),
        ..cmd1.clone()
    };
    assert_eq!(
        port.dispatch(cmd2.clone(), valid_auth.clone()),
        Err(DispatchReject::Backpressure {
            lane: OffloadLane::Profile,
            limit: 1,
        })
    );

    // Cancel before start frees the queue; cancelling twice yields NotFound.
    assert_eq!(port.cancel(OpId(101)), CancelOutcome::CancelledBeforeStart);
    assert_eq!(port.cancel(OpId(101)), CancelOutcome::NotFound);

    // Lifecycle transitions block admission deterministically (C02).
    port.state.lock().unwrap().lifecycle = LifecycleState::Suspending;
    assert_eq!(
        port.dispatch(cmd2.clone(), valid_auth.clone()),
        Err(DispatchReject::Suspending)
    );
    port.state.lock().unwrap().lifecycle = LifecycleState::Resuming;
    assert_eq!(
        port.dispatch(cmd2.clone(), valid_auth.clone()),
        Err(DispatchReject::Resuming)
    );
    port.state.lock().unwrap().lifecycle = LifecycleState::ShuttingDown;
    assert_eq!(
        port.dispatch(cmd2, valid_auth),
        Err(DispatchReject::RuntimeShuttingDown)
    );

    // Verify C02 ownership/health/thermal enums.
    assert_eq!(OwnershipState::Free.generation(), None);
    assert_eq!(OwnershipState::Claimed(3).generation(), Some(3));
    assert_eq!(OwnershipState::Revoking(3).generation(), Some(3));
    assert_eq!(OwnershipState::Fenced(3).generation(), Some(3));
    assert_ne!(port.state.lock().unwrap().health, HealthState::Poisoned);
    assert_ne!(
        port.state.lock().unwrap().thermal,
        ThermalState::ManualArmed
    );
}

// ============================================================================
// 3. C03: LiveUccdBackend / GetDriverHealthJSON on MockPlatformBackend
// ============================================================================

#[test]
fn c03_get_driver_health_json_mock_backend_preserves_schema_and_diagnostics() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (backend, platform, _sysfs) = build_mock_backend(tmp.path(), None);

    // Healthy mock platform path.
    let raw_healthy = backend.get_driver_health_json();
    let healthy_json: Value =
        serde_json::from_str(&raw_healthy).expect("GetDriverHealthJSON must be valid JSON");
    let healthy_obj = healthy_json
        .as_object()
        .expect("GetDriverHealthJSON root must be a JSON object");

    assert_eq!(
        healthy_obj.get("healthy").and_then(Value::as_bool),
        Some(true),
        "available MockPlatformBackend must report healthy=true: {healthy_json}"
    );
    assert_eq!(
        healthy_obj.get("kernel").and_then(Value::as_str),
        Some("6.12.0-v1.1-contract-test")
    );
    assert_eq!(
        healthy_obj
            .get("issues")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(0)
    );
    assert_eq!(healthy_obj.get("message").and_then(Value::as_str), Some(""));
    assert!(
        healthy_obj
            .get("startupState")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty()),
        "startupState must be a non-empty string: {healthy_json}"
    );
    assert!(
        healthy_obj
            .get("platformBackend")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty()),
        "platformBackend must be a non-empty string: {healthy_json}"
    );

    // Degraded / unavailable platform path must flip healthy=false and emit diagnostic issues
    // while keeping every legacy schema key intact.
    platform.set_available(false);
    let raw_degraded = backend.get_driver_health_json();
    let degraded_json: Value = serde_json::from_str(&raw_degraded)
        .expect("degraded GetDriverHealthJSON must be valid JSON");
    let degraded_obj = degraded_json
        .as_object()
        .expect("degraded GetDriverHealthJSON root must be a JSON object");

    assert_eq!(
        degraded_obj.get("healthy").and_then(Value::as_bool),
        Some(false),
        "unavailable platform must report healthy=false: {degraded_json}"
    );
    let issues = degraded_obj
        .get("issues")
        .and_then(Value::as_array)
        .expect("issues must be an array");
    assert!(
        !issues.is_empty(),
        "unavailable platform must report at least one diagnostic issue: {degraded_json}"
    );
    assert!(
        degraded_obj
            .get("message")
            .and_then(Value::as_str)
            .is_some_and(|m| !m.is_empty()),
        "unavailable platform must include a non-empty diagnostic message: {degraded_json}"
    );
    for required_key in [
        "healthy",
        "kernel",
        "issues",
        "message",
        "startupState",
        "platformBackend",
    ] {
        assert!(
            degraded_obj.contains_key(required_key),
            "missing required GetDriverHealthJSON key `{required_key}`: {degraded_json}"
        );
    }
}

// ============================================================================
// 4. C08: MockClock in ucc-hardware + deterministic time in uccd without Instant::now()
// ============================================================================

#[test]
fn c08_hardware_mock_clock_drives_deterministic_time_in_uccd() {
    let clock = Arc::new(MockClock::new());
    let boot_a = [0xA1; 16];
    let boot_b = [0xB2; 16];
    clock.set_boot_id(boot_a);
    clock.set_awake_now(1_000_000);
    clock.set_boot_time_ns(1_000_000);

    let t0 = clock.now();
    assert_eq!(clock.elapsed_since(t0), Duration::ZERO);
    assert_eq!(clock.awake_now(), 1_000_000);
    assert_eq!(clock.boot_time_ns(), 1_000_000);
    assert_eq!(clock.boot_id(), boot_a);

    // Inject MockClock into LiveUccdBackend — no wall Instant::now() or thread::sleep needed.
    let tmp = tempfile::tempdir().expect("tempdir");
    let (backend, _platform, _sysfs) = build_mock_backend(tmp.path(), Some(clock.clone()));
    backend.activate_hardware();

    // Advance deterministic awake+boot time by 250ms.
    clock.advance(Duration::from_millis(250));
    assert_eq!(clock.elapsed_since(t0), Duration::from_millis(250));
    assert_eq!(clock.awake_now(), 251_000_000);
    assert_eq!(clock.boot_time_ns(), 251_000_000);

    // Bridge ucc_hardware::Clock readings into ucc_core::clock::OpDeadline.
    let awake_deadline = OpDeadline::Awake(AwakeDeadline(AwakeInstant::from_millis(300)));
    let boot_deadline = OpDeadline::Boot(BootTimestamp::new(boot_a, 500_000_000));
    let cal_now = CalendarTimestamp::from_nanos(0);

    let boot_now = BootTimestamp::new(clock.boot_id(), clock.boot_time_ns());
    assert!(!awake_deadline.is_expired(
        AwakeInstant::from_nanos(clock.awake_now()),
        boot_now,
        cal_now
    ));
    assert!(!boot_deadline.is_expired(
        AwakeInstant::from_nanos(clock.awake_now()),
        boot_now,
        cal_now
    ));

    // Simulate suspend: advance boot_time_ns only (awake_now stays frozen).
    clock.advance_boot_time(Duration::from_millis(400));
    assert_eq!(clock.awake_now(), 251_000_000);
    assert_eq!(clock.boot_time_ns(), 651_000_000);

    let boot_after_sleep = BootTimestamp::new(clock.boot_id(), clock.boot_time_ns());
    assert!(!awake_deadline.is_expired(
        AwakeInstant::from_nanos(clock.awake_now()),
        boot_after_sleep,
        cal_now
    ));
    assert!(boot_deadline.is_expired(
        AwakeInstant::from_nanos(clock.awake_now()),
        boot_after_sleep,
        cal_now
    ));

    // Simulate reboot via MockClock::set_boot_id and confirm immediate Boot lease invalidation.
    let future_boot_lease = OpDeadline::Boot(BootTimestamp::new(boot_a, u64::MAX - 1));
    assert!(!future_boot_lease.is_expired(
        AwakeInstant::from_nanos(clock.awake_now()),
        boot_after_sleep,
        cal_now
    ));
    clock.set_boot_id(boot_b);
    let boot_after_reboot = BootTimestamp::new(clock.boot_id(), clock.boot_time_ns());
    assert!(future_boot_lease.is_expired(
        AwakeInstant::from_nanos(clock.awake_now()),
        boot_after_reboot,
        cal_now
    ));

    // Confirm backend remains operational and healthy under deterministic MockClock.
    let health: Value =
        serde_json::from_str(&backend.get_driver_health_json()).expect("valid health json");
    assert_eq!(health.get("healthy").and_then(Value::as_bool), Some(true));
    backend.shutdown();
}
