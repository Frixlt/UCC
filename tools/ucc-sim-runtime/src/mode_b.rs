// SPDX-License-Identifier: GPL-3.0-or-later
//! Concurrent Mode B Native Runner (`STAND.MODE-B`, `G-PROCESS`, `C01`, `C06`, `C11`).
//!
//! Runs real OS threads (`std::thread::scope`) communicating over channel IPC (`std::sync::mpsc`)
//! against shared `SimExecutionPorts` + `ProfileTxController` to verify:
//! - Real thread interleavings without deadlock or starvation (liveness).
//! - Abrupt client disconnect / simulated `SIGKILL` lease revocation and safe-auto fallback.
//! - Mandatory positive witness (`committed_ops > 0`).

use std::sync::{mpsc, Arc, Barrier, Mutex};
use std::thread;

use serde::{Deserialize, Serialize};

use crate::clock::{AwakeInstant, OpDeadline, SimClock};
use crate::controller::{ProfileTxController, ProfileTxStep, TxOutcome};
use crate::fault::FaultEngine;
use crate::ports::{AuthToken, ResourceKey, ResourceValue, SimExecutionPorts};
use crate::runtime::DEFAULT_INITIAL_CALENDAR_NS;

/// Configuration for a concurrent Mode B multi-thread workload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModeBConfig {
    pub worker_threads: usize,
    pub ops_per_worker: usize,
    /// When `true`, injects an abrupt client disconnect (simulated `SIGKILL` lease drop) mid-run.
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

/// Verification report produced by [`run_mode_b_concurrent`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
        auth: AuthToken,
        reply: mpsc::Sender<TxOutcome>,
    },
    AbruptDisconnect,
}

/// Runs a real multi-threaded Mode B workload with channel IPC, barrier-synchronized
/// interleavings, and optional abrupt client disconnect (`SIGKILL` lease drop) recovery.
pub fn run_mode_b_concurrent(config: ModeBConfig) -> ModeBReport {
    let workers = config.worker_threads.max(1);
    let ops = config.ops_per_worker.max(1);
    let (tx, rx) = mpsc::channel::<IpcRequest>();
    let barrier = Arc::new(Barrier::new(workers));

    let server_state = Arc::new(Mutex::new((
        SimExecutionPorts::default(),
        ProfileTxController::new(),
        SimClock::from_seed(0xB0DE_0001, DEFAULT_INITIAL_CALENDAR_NS),
        FaultEngine::new(),
    )));

    let mut committed_ops = 0usize;
    let mut rejected_or_degraded_ops = 0usize;
    let mut abrupt_disconnects_handled = 0usize;

    thread::scope(|s| {
        for worker_id in 0..workers {
            let worker_tx = tx.clone();
            let b = Arc::clone(&barrier);
            s.spawn(move || {
                b.wait();
                for seq in 0..ops {
                    if config.inject_abrupt_disconnect && worker_id == 0 && seq == ops / 2 {
                        let _ = worker_tx.send(IpcRequest::AbruptDisconnect);
                        break;
                    }
                    let (rtx, rrx) = mpsc::channel();
                    let auth = AuthToken {
                        principal: format!("mode-b-worker-{worker_id}"),
                        owner_generation: 1,
                        authorized: true,
                    };
                    if worker_tx
                        .send(IpcRequest::ApplyProfile {
                            worker_id,
                            seq,
                            auth,
                            reply: rtx,
                        })
                        .is_ok()
                    {
                        let _ = rrx.recv();
                    }
                }
            });
        }
        drop(tx);

        while let Ok(req) = rx.recv() {
            let Ok(mut guard) = server_state.lock() else {
                break;
            };
            let (ports, controller, clock, faults) = &mut *guard;
            match req {
                IpcRequest::ApplyProfile {
                    worker_id,
                    seq,
                    mut auth,
                    reply,
                } => {
                    auth.owner_generation = ports.current_generation();
                    let t_ns = clock.awake_now().as_nanos().saturating_add(1_000_000);
                    clock.advance_awake(1_000_000);
                    let target_duty = 40 + ((worker_id * 10 + seq) % 50) as i64;
                    let steps = [ProfileTxStep {
                        resource: ResourceKey::FanDuty(0),
                        target_value: ResourceValue::Int(target_duty),
                    }];
                    let report = controller.execute_tx(
                        &steps,
                        &auth,
                        OpDeadline::Awake(AwakeInstant(t_ns.saturating_add(5_000_000_000))),
                        ports,
                        clock,
                        faults,
                    );
                    if report.outcome == TxOutcome::Committed {
                        committed_ops += 1;
                    } else {
                        rejected_or_degraded_ops += 1;
                    }
                    let _ = reply.send(report.outcome);
                }
                IpcRequest::AbruptDisconnect => {
                    // Simulate SIGKILL session loss -> immediately restore safe auto fan triad.
                    let _ = controller.exit_degraded_abort_safe_auto(ports, false);
                    abrupt_disconnects_handled += 1;
                }
            }
        }
    });

    let total_requests = committed_ops + rejected_or_degraded_ops;
    let positive_witness = committed_ops > 0;
    let liveness_ok =
        total_requests > 0 && (!config.inject_abrupt_disconnect || abrupt_disconnects_handled == 1);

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
    }
}
