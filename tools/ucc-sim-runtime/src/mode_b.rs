// SPDX-License-Identifier: GPL-3.0-or-later
//! Concurrent Mode B Runner (`STAND.MODE-B`, `G-SIM`).
//!
//! Exercises multi-threaded client contention over an IPC-style channel against a shared
//! `ProfileTxController` + `SimExecutionPorts`, including interleaving and abrupt client
//! disconnect (`SIGKILL` / safe-auto fan triad recovery + ownership generation fencing).

use std::sync::{mpsc, Barrier};
use std::thread;

use crate::clock::{AwakeInstant, OpDeadline, SimClock};
use crate::controller::{ControllerHealth, ProfileTxController, ProfileTxStep, TxOutcome};
use crate::fault::FaultEngine;
use crate::ports::{
    AuthToken, CommandPort, DispatchReject, EffectCommand, OwnershipState, ResourceKey,
    ResourceValue, SimExecutionPorts, WriteOrigin,
};

/// Configuration for a concurrent Mode B workload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeBConfig {
    pub worker_threads: usize,
    pub ops_per_worker: usize,
    pub inject_abrupt_disconnect: bool,
}

impl Default for ModeBConfig {
    fn default() -> Self {
        Self {
            worker_threads: 4,
            ops_per_worker: 8,
            inject_abrupt_disconnect: true,
        }
    }
}

/// Summary report from a Mode B concurrent execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModeBReport {
    pub worker_threads: usize,
    pub total_requests: usize,
    pub committed_ops: usize,
    pub rejected_or_degraded_ops: usize,
    pub abrupt_disconnects_handled: usize,
    pub positive_witness: bool,
    pub liveness_ok: bool,
}

enum IpcRequest {
    ApplyProfile {
        worker_id: usize,
        seq: usize,
        arm_manual_triad: bool,
    },
    AbruptDisconnect {
        worker_id: usize,
    },
}

/// Runs a multi-threaded Mode B concurrency workload over an IPC channel with real thread
/// interleaving, manual-triad arming, safe-auto triad restoration, and generation fencing.
#[must_use]
pub fn run_mode_b_concurrent(config: ModeBConfig) -> ModeBReport {
    let workers = config.worker_threads.clamp(1, 64);
    let ops = config.ops_per_worker.clamp(1, 10_000);

    let mut ports = SimExecutionPorts::new(16);
    let mut controller = ProfileTxController::new();
    let mut clock = SimClock::new(
        [0x42; 16],
        1_000_000_000,
        1_000_000_000,
        1_767_225_600_000_000_000,
    );
    let mut faults = FaultEngine::default();

    let (tx, rx) = mpsc::sync_channel::<IpcRequest>(workers);
    let barrier = Barrier::new(workers);
    let mut reply_txs = Vec::with_capacity(workers);
    let mut reply_rxs = Vec::with_capacity(workers);
    for _ in 0..workers {
        let (rtx, rrx) = mpsc::sync_channel::<()>(1);
        reply_txs.push(rtx);
        reply_rxs.push(rrx);
    }
    let mut worker_auths: Vec<AuthToken> = (0..workers)
        .map(|worker_id| AuthToken {
            principal: format!("mode-b-worker-{worker_id}"),
            owner_generation: 1,
            authorized: true,
        })
        .collect();

    let mut committed_ops = 0usize;
    let mut rejected_or_degraded_ops = 0usize;
    let mut abrupt_disconnects_handled = 0usize;

    thread::scope(|s| {
        for (worker_id, rrx) in reply_rxs.into_iter().enumerate() {
            let worker_tx = tx.clone();
            let b = &barrier;
            s.spawn(move || {
                b.wait();
                let disconnect_after_seq = if ops >= 2 { ops / 2 } else { 1 };
                for seq in 0..ops {
                    let arm_manual_triad = worker_id == 0 && seq == 0;
                    if worker_tx
                        .send(IpcRequest::ApplyProfile {
                            worker_id,
                            seq,
                            arm_manual_triad,
                        })
                        .is_ok()
                    {
                        let _ = rrx.recv();
                    }
                    if config.inject_abrupt_disconnect
                        && worker_id == 0
                        && seq + 1 == disconnect_after_seq
                    {
                        if worker_tx
                            .send(IpcRequest::AbruptDisconnect { worker_id })
                            .is_ok()
                        {
                            let _ = rrx.recv();
                        }
                        break;
                    }
                }
            });
        }
        drop(tx);

        while let Ok(req) = rx.recv() {
            match req {
                IpcRequest::ApplyProfile {
                    worker_id,
                    seq,
                    arm_manual_triad,
                } => {
                    let auth = &mut worker_auths[worker_id];
                    auth.owner_generation = ports.current_generation();
                    let t_ns = clock.awake_now().as_nanos().saturating_add(1_000_000);
                    clock.advance_awake(1_000_000);
                    let target_duty =
                        40 + (worker_id.saturating_mul(10).saturating_add(seq) % 50) as i64;
                    let deadline =
                        OpDeadline::Awake(AwakeInstant(t_ns.saturating_add(5_000_000_000)));
                    let report = if arm_manual_triad {
                        let steps = [
                            ProfileTxStep {
                                resource: ResourceKey::FanMode,
                                target_value: ResourceValue::Text("manual".to_owned()),
                            },
                            ProfileTxStep {
                                resource: ResourceKey::Pwup,
                                target_value: ResourceValue::Bool(true),
                            },
                            ProfileTxStep {
                                resource: ResourceKey::ModeEnable,
                                target_value: ResourceValue::Bool(true),
                            },
                            ProfileTxStep {
                                resource: ResourceKey::FanDuty(0),
                                target_value: ResourceValue::Int(target_duty),
                            },
                        ];
                        controller.execute_tx(
                            &steps,
                            auth,
                            deadline,
                            &mut ports,
                            &clock,
                            &mut faults,
                        )
                    } else {
                        let steps = [ProfileTxStep {
                            resource: ResourceKey::FanDuty(0),
                            target_value: ResourceValue::Int(target_duty),
                        }];
                        controller.execute_tx(
                            &steps,
                            auth,
                            deadline,
                            &mut ports,
                            &clock,
                            &mut faults,
                        )
                    };
                    if report.outcome == TxOutcome::Committed {
                        committed_ops += 1;
                    } else {
                        rejected_or_degraded_ops += 1;
                    }
                    let _ = reply_txs[worker_id].send(());
                }
                IpcRequest::AbruptDisconnect { worker_id } => {
                    let stale_gen = ports.current_generation();
                    let health = controller.exit_degraded_abort_safe_auto(&mut ports, false);
                    let fan_auto = ports
                        .read_resource(&ResourceKey::FanMode)
                        .is_some_and(|s| matches!(&s.value, ResourceValue::Text(v) if v == "auto"));
                    let pwup_off = ports
                        .read_resource(&ResourceKey::Pwup)
                        .is_some_and(|s| s.value == ResourceValue::Bool(false));
                    let mode_off = ports
                        .read_resource(&ResourceKey::ModeEnable)
                        .is_some_and(|s| s.value == ResourceValue::Bool(false));
                    let triad_ok =
                        health == ControllerHealth::Healthy && fan_auto && pwup_off && mode_off;
                    ports.execution.ownership =
                        OwnershipState::Claimed(stale_gen.saturating_add(1));
                    let fence_cmd = EffectCommand {
                        tx_id: u64::MAX,
                        resource: ResourceKey::FanDuty(0),
                        target_value: ResourceValue::Int(80),
                        deadline: OpDeadline::Awake(AwakeInstant(
                            clock.awake_now().as_nanos().saturating_add(1_000_000_000),
                        )),
                        origin: WriteOrigin::Normal(0),
                        lane: "fan".to_owned(),
                    };
                    let stale_auth = &mut worker_auths[worker_id];
                    stale_auth.owner_generation = stale_gen;
                    let fenced = matches!(
                        ports.dispatch(fence_cmd, stale_auth),
                        Err(DispatchReject::StaleGeneration { .. })
                    );
                    let ok = triad_ok && fenced;
                    if ok {
                        abrupt_disconnects_handled += 1;
                    }
                    let _ = reply_txs[worker_id].send(());
                }
            }
        }
        drop(rx);
        drop(reply_txs);
    });

    let total_requests = committed_ops + rejected_or_degraded_ops;
    let disconnect_after_seq = if ops >= 2 { ops / 2 } else { 1 };
    let expected_requests = if config.inject_abrupt_disconnect {
        disconnect_after_seq.saturating_add((workers - 1).saturating_mul(ops))
    } else {
        workers.saturating_mul(ops)
    };
    let positive_witness = committed_ops > 0;
    let liveness_ok = total_requests == expected_requests
        && (!config.inject_abrupt_disconnect || abrupt_disconnects_handled == 1);

    ModeBReport {
        worker_threads: workers,
        total_requests,
        committed_ops,
        rejected_or_degraded_ops,
        abrupt_disconnects_handled,
        positive_witness,
        liveness_ok,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_b_concurrent_runner_handles_interleavings_and_abrupt_disconnect() {
        let report = run_mode_b_concurrent(ModeBConfig {
            worker_threads: 4,
            ops_per_worker: 6,
            inject_abrupt_disconnect: true,
        });
        assert!(report.positive_witness);
        assert!(report.liveness_ok);
        assert_eq!(report.abrupt_disconnects_handled, 1);
        assert!(report.committed_ops >= 18);

        let one_by_one = run_mode_b_concurrent(ModeBConfig {
            worker_threads: 1,
            ops_per_worker: 1,
            inject_abrupt_disconnect: true,
        });
        assert!(one_by_one.positive_witness);
        assert!(one_by_one.liveness_ok);
        assert_eq!(one_by_one.abrupt_disconnects_handled, 1);

        let clean = run_mode_b_concurrent(ModeBConfig {
            worker_threads: 2,
            ops_per_worker: 3,
            inject_abrupt_disconnect: false,
        });
        assert!(clean.positive_witness);
        assert!(clean.liveness_ok);
        assert_eq!(clean.abrupt_disconnects_handled, 0);
        assert_eq!(clean.committed_ops, 6);
    }
}
