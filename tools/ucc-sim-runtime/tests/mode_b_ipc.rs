// SPDX-License-Identifier: GPL-3.0-or-later
//! Real multi-process & native Unix domain socket integration test for `STAND.MODE-B` (Issue #42).
//!
//! Spawns isolated OS child processes (`std::env::current_exe()`) communicating with a live
//! `ucc-daemon-core::ActionExecutor` + `LeaseManager` over a private ephemeral Unix domain socket
//! (zero host device I/O) and verifies:
//! 1. Positive completion across real process & IPC boundaries with distinct child PIDs;
//! 2. Real transport disconnect (`EOF`) triggering automatic `SessionBound` lease cleanup;
//! 3. Real OS `SIGKILL` (`Child::kill()`) triggering kernel fd teardown & lease cleanup;
//! 4. Starvation / liveness across all surviving worker processes;
//! 5. Reproducible structured record + SHA-256 digest of witnessed cross-process interleavings.

#![forbid(unsafe_code)]
#![deny(clippy::disallowed_types)]

#[cfg(unix)]
use std::collections::BTreeSet;

#[cfg(unix)]
use ucc_sim_runtime::mode_b_ipc::{
    run_mode_b_ipc_worker_from_env, run_mode_b_multiprocess_ipc, IpcInterleavingEventKind,
    ModeBProcessConfig,
};

#[cfg(unix)]
#[test]
fn mode_b_worker_subprocess_entrypoint() {
    let ran = run_mode_b_ipc_worker_from_env().expect("Mode B IPC worker subprocess failed");
    let _ = ran;
}

#[cfg(unix)]
#[test]
fn stand_mode_b_real_multiprocess_ipc_disconnect_sigkill_and_liveness() {
    let exe = std::env::current_exe().expect("resolve integration test binary path");
    let report = run_mode_b_multiprocess_ipc(
        ModeBProcessConfig {
            normal_workers: 3,
            ops_per_worker: 6,
            inject_abrupt_disconnect: true,
            inject_sigkill: true,
        },
        &exe,
        &[
            "--exact",
            "mode_b_worker_subprocess_entrypoint",
            "--nocapture",
        ],
    )
    .expect("real multi-process Mode B IPC run must succeed");

    assert_eq!(report.transport, "unix-domain-socket");
    assert!(
        report.positive_witness,
        "missing positive witness: {report:?}"
    );
    assert!(
        report.liveness_ok,
        "liveness/starvation check failed: {report:?}"
    );
    assert_eq!(report.abrupt_disconnect_cleanups, 1);
    assert_eq!(report.sigkill_cleanups, 1);
    assert_eq!(report.spawned_pids.len(), 5);

    // Every worker must be a distinct real OS child process (PID != server_pid).
    let unique_pids: BTreeSet<u32> = report.spawned_pids.iter().copied().collect();
    assert_eq!(unique_pids.len(), 5);
    assert!(!unique_pids.contains(&report.server_pid));

    // Zero starvation: every surviving normal worker completed all 6 operations.
    for worker_id in 0..3 {
        assert_eq!(
            report.per_worker_committed.get(&worker_id).copied(),
            Some(6),
            "worker {worker_id} was starved"
        );
    }

    // Reproducible interleaving trace must record real disconnect + SIGKILL cleanups and valid SHA-256.
    assert_eq!(report.total_committed_ops, 20);
    assert_eq!(report.interleaving_digest_sha256.len(), 64);
    assert!(report
        .interleaving_digest_sha256
        .chars()
        .all(|c| c.is_ascii_hexdigit()));
    assert!(
        !report
            .witnessed_interleavings
            .iter()
            .any(|e| e.kind == IpcInterleavingEventKind::SessionRevokedOnError),
        "no worker session should be revoked on protocol error during healthy IPC run"
    );
    assert!(report
        .witnessed_interleavings
        .iter()
        .any(|e| e.kind == IpcInterleavingEventKind::SessionRevokedOnDisconnect));
    assert!(report
        .witnessed_interleavings
        .iter()
        .any(|e| e.kind == IpcInterleavingEventKind::SessionRevokedOnSigkill));
    assert!(
        !report
            .witnessed_interleavings
            .iter()
            .any(|e| e.kind == IpcInterleavingEventKind::ActionRejected),
        "no worker action should be rejected during healthy IPC run"
    );
    assert_eq!(
        report.final_active_leases, 0,
        "all SessionBound leases must be cleaned up by end of multi-process IPC run"
    );
    assert!(
        report.final_temp_profile_reconciled,
        "TempProfile desired state must reconcile back to base_profile_id after disconnect/SIGKILL"
    );
    let distinct_event_pids: BTreeSet<u32> = report
        .witnessed_interleavings
        .iter()
        .map(|e| e.worker_pid)
        .collect();
    assert_eq!(distinct_event_pids, unique_pids);
}
