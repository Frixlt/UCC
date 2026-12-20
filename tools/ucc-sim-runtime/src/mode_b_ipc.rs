// SPDX-License-Identifier: GPL-3.0-or-later
//! Real Multi-Process & Native IPC Mode B Harness (`STAND.MODE-B`, Issue #42).
//!
//! Launches isolated OS child processes communicating with a live `ucc-daemon-core`
//! `ActionExecutor` + `LeaseManager` over a real native Unix domain socket (`UnixListener` /
//! `UnixStream`) with fixture hardware only (zero host device I/O). Captures:
//! - Positive completion across real process & socket IPC boundaries;
//! - Real transport disconnect (`EOF`) triggering automatic `SessionBound` lease cleanup;
//! - Real abrupt process death (`Child::kill()` / `SIGKILL`) triggering kernel fd teardown,
//!   socket `EOF`, automatic `SessionBound` lease cleanup, and post-revoke fencing;
//! - Starvation / liveness checks across all surviving worker processes;
//! - Reproducible structured record + SHA-256 digest of witnessed cross-process interleavings.

#[cfg(unix)]
use std::collections::BTreeMap;
#[cfg(unix)]
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(unix)]
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::{Child, Command, Stdio};
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
#[cfg(unix)]
use std::sync::{mpsc, Arc, Mutex};
#[cfg(unix)]
use std::thread;
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use ucc_contracts::{
    ActionEnvelope, ActionErrorCode, ActionOrigin, ActionOutcome, ActionPayload, ActionRequest,
    AuthContext, CallerPrincipal, CoreCommand, LeaseScope, LeaseSpec, PrivilegeLevel,
    SessionIdentity, TrustZone, CONTRACT_VERSION,
};
#[cfg(unix)]
use ucc_core::clock::DeterministicClock;
#[cfg(unix)]
use ucc_daemon_core::LeaseQuotas;

#[cfg(unix)]
use crate::m16_integration::M16StandHarness;
#[cfg(unix)]
use crate::math::{digest_to_hex, sha256_hex, Sha256Hasher};

/// Environment variables passed to isolated Mode B child worker processes.
pub const ENV_MODE_B_SOCKET: &str = "UCC_MODE_B_WORKER_SOCKET";
pub const ENV_MODE_B_WORKER_ID: &str = "UCC_MODE_B_WORKER_ID";
pub const ENV_MODE_B_WORKER_OPS: &str = "UCC_MODE_B_WORKER_OPS";
pub const ENV_MODE_B_WORKER_MODE: &str = "UCC_MODE_B_WORKER_MODE";

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkerBehaviorMode {
    Normal,
    AbruptDisconnect,
    SigkillTarget,
}

#[cfg(unix)]
impl WorkerBehaviorMode {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::AbruptDisconnect => "disconnect",
            Self::SigkillTarget => "sigkill",
        }
    }

    fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "normal" => Ok(Self::Normal),
            "disconnect" => Ok(Self::AbruptDisconnect),
            "sigkill" => Ok(Self::SigkillTarget),
            other => Err(format!("unknown Mode B worker mode: {other}")),
        }
    }
}

/// Configuration for a real multi-process Mode B IPC run.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModeBProcessConfig {
    pub normal_workers: usize,
    pub ops_per_worker: usize,
    pub inject_abrupt_disconnect: bool,
    pub inject_sigkill: bool,
}

#[cfg(unix)]
impl Default for ModeBProcessConfig {
    fn default() -> Self {
        Self {
            normal_workers: 3,
            ops_per_worker: 6,
            inject_abrupt_disconnect: true,
            inject_sigkill: true,
        }
    }
}

/// Event kind recorded in the reproducible cross-process interleaving log.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IpcInterleavingEventKind {
    Connected,
    ActionCommitted,
    ActionRejected,
    SessionRevokedOnDisconnect,
    SessionRevokedOnSigkill,
    SessionRevokedOnError,
    CleanDisconnect,
}

/// Single witnessed cross-process interleaving event recorded by the Mode B IPC daemon.
#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IpcInterleavingEvent {
    pub seq_index: usize,
    pub worker_id: usize,
    pub worker_pid: u32,
    pub kind: IpcInterleavingEventKind,
    pub active_leases_after: usize,
}

/// Summary report of a real multi-process Mode B IPC execution.
#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModeBProcessReport {
    pub transport: String,
    pub server_pid: u32,
    pub spawned_pids: Vec<u32>,
    #[serde(deserialize_with = "crate::math::deserialize_unique_btreemap")]
    pub per_worker_committed: BTreeMap<usize, usize>,
    pub total_committed_ops: usize,
    pub abrupt_disconnect_cleanups: usize,
    pub sigkill_cleanups: usize,
    pub final_active_leases: usize,
    pub final_temp_profile_reconciled: bool,
    pub positive_witness: bool,
    pub liveness_ok: bool,
    pub witnessed_interleavings: Vec<IpcInterleavingEvent>,
    pub interleaving_digest_sha256: String,
}

#[cfg(unix)]
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum IpcWireRequest {
    Hello {
        worker_id: usize,
        worker_pid: u32,
        mode: WorkerBehaviorMode,
    },
    SetTempProfile {
        seq: usize,
        profile_id: String,
        idem_key: String,
    },
    HoldForSigkill,
    Goodbye,
}

#[cfg(unix)]
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum IpcWireResponse {
    Ack,
    ActionResult { committed: bool },
    ReadyForSigkill,
}

#[cfg(unix)]
struct SocketDirGuard(PathBuf);

#[cfg(unix)]
impl Drop for SocketDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// RAII child-process guard ensuring no orphan/zombie worker leaks on early error or timeout.
#[cfg(unix)]
struct ChildGuard {
    child: Option<Child>,
    pid: u32,
}

#[cfg(unix)]
impl ChildGuard {
    fn new(child: Child) -> Self {
        let pid = child.id();
        Self {
            child: Some(child),
            pid,
        }
    }

    fn pid(&self) -> u32 {
        self.pid
    }

    fn kill_and_wait(&mut self) -> Result<(), String> {
        if let Some(mut child) = self.child.take() {
            let kill_res = child.kill();
            let _ = child.wait();
            kill_res.map_err(|e| format!("SIGKILL worker child pid {}: {e}", self.pid))?;
        }
        Ok(())
    }

    fn wait_bounded(&mut self, timeout: Duration, label: &str) -> Result<(), String> {
        let Some(mut child) = self.child.take() else {
            return Ok(());
        };
        let deadline = Instant::now() + timeout;
        let mut backoff = Duration::from_micros(100);
        let max_backoff = Duration::from_millis(2);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    return if status.success() {
                        Ok(())
                    } else {
                        Err(format!("{label} (pid {}) exited with {status}", self.pid))
                    };
                }
                Ok(None) => {
                    let now = Instant::now();
                    if now >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(format!(
                            "{label} (pid {}) timed out after {timeout:?}",
                            self.pid
                        ));
                    }
                    let remaining = deadline.saturating_duration_since(now);
                    thread::sleep(backoff.min(remaining));
                    backoff = (backoff * 2).min(max_backoff);
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("wait {label} (pid {}): {e}", self.pid));
                }
            }
        }
    }
}

#[cfg(unix)]
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// RAII guard for the accept thread so early returns never leak a detached spinning loop.
#[cfg(unix)]
struct AcceptThreadGuard {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl AcceptThreadGuard {
    fn stop_and_join(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(unix)]
impl Drop for AcceptThreadGuard {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

#[cfg(unix)]
fn send_json_line<T: Serialize>(
    stream: &mut UnixStream,
    write_buf: &mut Vec<u8>,
    msg: &T,
) -> Result<(), String> {
    write_buf.clear();
    serde_json::to_writer(&mut *write_buf, msg).map_err(|e| format!("serialize ipc msg: {e}"))?;
    write_buf.push(b'\n');
    stream
        .write_all(write_buf)
        .and_then(|()| stream.flush())
        .map_err(|e| format!("write ipc msg: {e}"))
}

#[cfg(unix)]
enum IpcReadOutcome<T> {
    Message(T),
    Disconnected,
    TimedOut,
    ProtocolError(String),
}

#[cfg(unix)]
fn read_json_line_outcome<T: for<'de> Deserialize<'de>>(
    reader: &mut BufReader<UnixStream>,
    read_buf: &mut String,
) -> IpcReadOutcome<T> {
    read_buf.clear();
    const MAX_IPC_LINE_BYTES: u64 = 64 * 1024;
    use std::io::Read as _;
    match reader
        .by_ref()
        .take(MAX_IPC_LINE_BYTES + 1)
        .read_line(read_buf)
    {
        Ok(0) => IpcReadOutcome::Disconnected,
        Ok(n) => {
            if n as u64 > MAX_IPC_LINE_BYTES
                || (n as u64 == MAX_IPC_LINE_BYTES && !read_buf.ends_with('\n'))
            {
                return IpcReadOutcome::ProtocolError(format!(
                    "ipc line exceeds safety cap {MAX_IPC_LINE_BYTES} bytes"
                ));
            }
            let trimmed = read_buf.trim();
            if trimmed.is_empty() {
                return IpcReadOutcome::ProtocolError("empty ipc line".to_owned());
            }
            match serde_json::from_str::<T>(trimmed) {
                Ok(msg) => IpcReadOutcome::Message(msg),
                Err(e) => IpcReadOutcome::ProtocolError(format!("deserialize ipc msg: {e}")),
            }
        }
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            IpcReadOutcome::TimedOut
        }
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::UnexpectedEof
            ) =>
        {
            IpcReadOutcome::Disconnected
        }
        Err(e) => IpcReadOutcome::ProtocolError(format!("read ipc msg: {e}")),
    }
}

#[cfg(unix)]
fn read_json_line<T: for<'de> Deserialize<'de>>(
    reader: &mut BufReader<UnixStream>,
    read_buf: &mut String,
) -> Result<Option<T>, String> {
    match read_json_line_outcome(reader, read_buf) {
        IpcReadOutcome::Message(m) => Ok(Some(m)),
        IpcReadOutcome::Disconnected => Ok(None),
        IpcReadOutcome::TimedOut => Err("read ipc msg: timed out".to_owned()),
        IpcReadOutcome::ProtocolError(e) => Err(e),
    }
}

/// Entrypoint executed inside each isolated child worker process.
///
/// Returns `Ok(false)` immediately when `UCC_MODE_B_WORKER_SOCKET` is not set (so a test binary
/// can call this unconditionally as a fast no-op during normal test discovery).
#[cfg(unix)]
pub fn run_mode_b_ipc_worker_from_env() -> Result<bool, String> {
    let Ok(socket_path) = std::env::var(ENV_MODE_B_SOCKET) else {
        return Ok(false);
    };
    let worker_id: usize = std::env::var(ENV_MODE_B_WORKER_ID)
        .map_err(|e| format!("missing {ENV_MODE_B_WORKER_ID}: {e}"))?
        .parse()
        .map_err(|e| format!("invalid {ENV_MODE_B_WORKER_ID}: {e}"))?;
    let ops: usize = std::env::var(ENV_MODE_B_WORKER_OPS)
        .map_err(|e| format!("missing {ENV_MODE_B_WORKER_OPS}: {e}"))?
        .parse()
        .map_err(|e| format!("invalid {ENV_MODE_B_WORKER_OPS}: {e}"))?;
    let mode_raw = std::env::var(ENV_MODE_B_WORKER_MODE)
        .map_err(|e| format!("missing {ENV_MODE_B_WORKER_MODE}: {e}"))?;
    let mode = WorkerBehaviorMode::parse(&mode_raw)?;

    let stream = UnixStream::connect(&socket_path)
        .map_err(|e| format!("worker {worker_id} connect({socket_path}): {e}"))?;
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let mut reader = BufReader::new(stream);
    let mut read_buf = String::with_capacity(256);
    let mut write_buf = Vec::with_capacity(256);

    send_json_line(
        reader.get_mut(),
        &mut write_buf,
        &IpcWireRequest::Hello {
            worker_id,
            worker_pid: std::process::id(),
            mode,
        },
    )?;
    let ack: Option<IpcWireResponse> = read_json_line(&mut reader, &mut read_buf)?;
    if !matches!(ack, Some(IpcWireResponse::Ack)) {
        return Err(format!(
            "worker {worker_id} expected Ack after Hello, got {ack:?}"
        ));
    }

    match mode {
        WorkerBehaviorMode::Normal => {
            for seq in 0..ops {
                send_json_line(
                    reader.get_mut(),
                    &mut write_buf,
                    &IpcWireRequest::SetTempProfile {
                        seq,
                        profile_id: format!("Proc-{worker_id}-{seq}"),
                        idem_key: format!("proc-idem-{worker_id}-{seq}"),
                    },
                )?;
                let resp: Option<IpcWireResponse> = read_json_line(&mut reader, &mut read_buf)?;
                if !matches!(
                    resp,
                    Some(IpcWireResponse::ActionResult { committed: true })
                ) {
                    return Err(format!(
                        "worker {worker_id} seq {seq} unexpected ipc response: {resp:?}"
                    ));
                }
            }
            send_json_line(reader.get_mut(), &mut write_buf, &IpcWireRequest::Goodbye)?;
            let _ = read_json_line::<IpcWireResponse>(&mut reader, &mut read_buf);
            Ok(true)
        }
        WorkerBehaviorMode::AbruptDisconnect => {
            send_json_line(
                reader.get_mut(),
                &mut write_buf,
                &IpcWireRequest::SetTempProfile {
                    seq: 0,
                    profile_id: format!("Disconnect-{worker_id}-0"),
                    idem_key: format!("disc-idem-{worker_id}-0"),
                },
            )?;
            let resp: Option<IpcWireResponse> = read_json_line(&mut reader, &mut read_buf)?;
            if !matches!(
                resp,
                Some(IpcWireResponse::ActionResult { committed: true })
            ) {
                return Err(format!(
                    "disconnect worker {worker_id} initial lease acquire failed: {resp:?}"
                ));
            }
            // Abruptly close socket without Goodbye so server observes real EOF.
            drop(reader);
            Ok(true)
        }
        WorkerBehaviorMode::SigkillTarget => {
            send_json_line(
                reader.get_mut(),
                &mut write_buf,
                &IpcWireRequest::SetTempProfile {
                    seq: 0,
                    profile_id: format!("Sigkill-{worker_id}-0"),
                    idem_key: format!("kill-idem-{worker_id}-0"),
                },
            )?;
            let resp: Option<IpcWireResponse> = read_json_line(&mut reader, &mut read_buf)?;
            if !matches!(
                resp,
                Some(IpcWireResponse::ActionResult { committed: true })
            ) {
                return Err(format!(
                    "sigkill worker {worker_id} initial lease acquire failed: {resp:?}"
                ));
            }
            send_json_line(
                reader.get_mut(),
                &mut write_buf,
                &IpcWireRequest::HoldForSigkill,
            )?;
            let ready: Option<IpcWireResponse> = read_json_line(&mut reader, &mut read_buf)?;
            if !matches!(ready, Some(IpcWireResponse::ReadyForSigkill)) {
                return Err(format!(
                    "sigkill worker {worker_id} expected ReadyForSigkill, got {ready:?}"
                ));
            }
            // Hold open socket until parent sends real SIGKILL (Child::kill()).
            thread::sleep(Duration::from_secs(30));
            Ok(true)
        }
    }
}

#[cfg(unix)]
fn record_event(
    events: &Mutex<Vec<IpcInterleavingEvent>>,
    worker_id: usize,
    worker_pid: u32,
    kind: IpcInterleavingEventKind,
    active_leases_after: usize,
) {
    let mut guard = events.lock().unwrap_or_else(|e| e.into_inner());
    let seq_index = guard.len();
    guard.push(IpcInterleavingEvent {
        seq_index,
        worker_id,
        worker_pid,
        kind,
        active_leases_after,
    });
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn handle_ipc_connection(
    stream: UnixStream,
    harness: Arc<M16StandHarness>,
    lease_ttl_ms: u64,
    events: Arc<Mutex<Vec<IpcInterleavingEvent>>>,
    per_worker_committed: Arc<Mutex<BTreeMap<usize, usize>>>,
    abrupt_disconnect_cleanups: Arc<AtomicUsize>,
    sigkill_cleanups: Arc<AtomicUsize>,
    sigkill_ready_tx: mpsc::Sender<u32>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let mut reader = BufReader::new(stream);
    let mut read_buf = String::with_capacity(256);
    let mut write_buf = Vec::with_capacity(256);

    let Ok(Some(IpcWireRequest::Hello {
        worker_id,
        worker_pid,
        mode,
    })) = read_json_line::<IpcWireRequest>(&mut reader, &mut read_buf)
    else {
        return;
    };

    let conn_id = format!("ipc-proc-{worker_id}-pid-{worker_pid}");
    let auth = AuthContext {
        principal: CallerPrincipal::unix_uid(
            1000u32.saturating_add(worker_id as u32),
            Some(conn_id.clone()),
        ),
        granted: PrivilegeLevel::ManageHardware,
        trust_zone: TrustZone::Zone3UserSession,
    };
    let session = SessionIdentity::new(conn_id, 1, auth.principal.quota_key.clone());
    let origin = ActionOrigin::Internal {
        component: format!("mode-b-ipc-worker-{worker_id}"),
    };

    let active_lease_count = || {
        harness.lease_manager.active_count_dual(
            harness.clock.awake_now().as_nanos(),
            harness.clock.boot_now(),
        )
    };

    record_event(
        &events,
        worker_id,
        worker_pid,
        IpcInterleavingEventKind::Connected,
        active_lease_count(),
    );
    if send_json_line(reader.get_mut(), &mut write_buf, &IpcWireResponse::Ack).is_err() {
        return;
    }

    let mut clean_goodbye = false;
    let mut real_disconnect = false;
    let mut local_committed = 0usize;
    loop {
        match read_json_line_outcome::<IpcWireRequest>(&mut reader, &mut read_buf) {
            IpcReadOutcome::Message(IpcWireRequest::SetTempProfile {
                seq,
                profile_id,
                idem_key,
            }) => {
                harness.clock.advance_boot(Duration::from_millis(1));
                harness.clock.advance_awake(Duration::from_millis(1));
                let corr =
                    ((worker_id as u64).wrapping_add(1) << 32) | (seq as u64).wrapping_add(1);
                let payload = ActionPayload::Core(CoreCommand::SetTempProfile { profile_id });
                let env = ActionEnvelope {
                    correlation_id: corr,
                    request: ActionRequest {
                        id: payload.action_id(),
                        schema_version: CONTRACT_VERSION,
                        idempotency_key: Some(idem_key),
                        expected_revision: None,
                        deadline_ms: None,
                        payload,
                        lease: Some(LeaseSpec {
                            scope: LeaseScope::SessionBound,
                            ttl_ms: Some(lease_ttl_ms),
                        }),
                    },
                    origin: origin.clone(),
                    auth: auth.clone(),
                    session: Some(session.clone()),
                };
                let resp = harness.executor.execute(env);
                let committed = matches!(resp.outcome, ActionOutcome::Applied { .. });
                if committed {
                    local_committed = local_committed.saturating_add(1);
                }
                record_event(
                    &events,
                    worker_id,
                    worker_pid,
                    if committed {
                        IpcInterleavingEventKind::ActionCommitted
                    } else {
                        IpcInterleavingEventKind::ActionRejected
                    },
                    active_lease_count(),
                );
                if send_json_line(
                    reader.get_mut(),
                    &mut write_buf,
                    &IpcWireResponse::ActionResult { committed },
                )
                .is_err()
                {
                    real_disconnect = true;
                    break;
                }
            }
            IpcReadOutcome::Message(IpcWireRequest::HoldForSigkill) => {
                if send_json_line(
                    reader.get_mut(),
                    &mut write_buf,
                    &IpcWireResponse::ReadyForSigkill,
                )
                .is_err()
                {
                    real_disconnect = true;
                    break;
                }
                let _ = sigkill_ready_tx.send(worker_pid);
            }
            IpcReadOutcome::Message(IpcWireRequest::Goodbye) => {
                clean_goodbye = true;
                let _ = send_json_line(reader.get_mut(), &mut write_buf, &IpcWireResponse::Ack);
                let _ = harness.executor.on_session_disconnected(&session);
                record_event(
                    &events,
                    worker_id,
                    worker_pid,
                    IpcInterleavingEventKind::CleanDisconnect,
                    active_lease_count(),
                );
                break;
            }
            IpcReadOutcome::Message(IpcWireRequest::Hello { .. }) => break,
            IpcReadOutcome::Disconnected => {
                real_disconnect = true;
                break;
            }
            IpcReadOutcome::TimedOut | IpcReadOutcome::ProtocolError(_) => break,
        }
    }

    if local_committed > 0 {
        let mut map = per_worker_committed
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *map.entry(worker_id).or_insert(0) += local_committed;
    }

    if !clean_goodbye {
        // Real abrupt socket EOF or SIGKILL kernel fd teardown: revoke SessionBound leases
        // and verify ADR-11 post-revoke resurrection fencing.
        let disconnect_res = harness.executor.on_session_disconnected(&session);
        let active_after = harness.active_leases_dto();
        let none_remaining = matches!(disconnect_res, Ok(count) if count > 0)
            && !active_after
                .leases
                .iter()
                .any(|l| l.session.as_ref() == Some(&session));

        let post_payload = ActionPayload::Core(CoreCommand::SetTempProfile {
            profile_id: "PostDisconnectResurrection".to_owned(),
        });
        let post_env = ActionEnvelope {
            correlation_id: ((worker_id as u64).wrapping_add(1) << 32) | 0xFFFF_FFFF,
            request: ActionRequest {
                id: post_payload.action_id(),
                schema_version: CONTRACT_VERSION,
                idempotency_key: Some(format!("post-revoke-{worker_id}-{worker_pid}")),
                expected_revision: None,
                deadline_ms: None,
                payload: post_payload,
                lease: Some(LeaseSpec {
                    scope: LeaseScope::SessionBound,
                    ttl_ms: Some(lease_ttl_ms),
                }),
            },
            origin,
            auth,
            session: Some(session),
        };
        let post_resp = harness.executor.execute(post_env);
        let fenced = matches!(
            &post_resp.outcome,
            ActionOutcome::Rejected(err)
                if err.code == ActionErrorCode::ValidationError
                    && err.message.contains("already revoked")
        );

        let kind = if !real_disconnect {
            IpcInterleavingEventKind::SessionRevokedOnError
        } else {
            match mode {
                WorkerBehaviorMode::SigkillTarget => {
                    if none_remaining && fenced {
                        sigkill_cleanups.fetch_add(1, Ordering::AcqRel);
                    }
                    IpcInterleavingEventKind::SessionRevokedOnSigkill
                }
                _ => {
                    if none_remaining && fenced {
                        abrupt_disconnect_cleanups.fetch_add(1, Ordering::AcqRel);
                    }
                    IpcInterleavingEventKind::SessionRevokedOnDisconnect
                }
            }
        };
        record_event(&events, worker_id, worker_pid, kind, active_lease_count());
    }
}

/// Runs a real multi-process Mode B workload across native Unix domain sockets against a live
/// production `ucc-daemon-core::ActionExecutor` + `LeaseManager` (`STAND.MODE-B`, Issue #42).
#[cfg(unix)]
pub fn run_mode_b_multiprocess_ipc(
    config: ModeBProcessConfig,
    worker_exe: &Path,
    worker_args: &[&str],
) -> Result<ModeBProcessReport, String> {
    static NEXT_SOCKET_SEQ: AtomicUsize = AtomicUsize::new(1);

    let normal_workers = config.normal_workers.clamp(1, 32);
    let ops = config.ops_per_worker.clamp(1, 10_000);
    let total_workers = normal_workers
        + usize::from(config.inject_abrupt_disconnect)
        + usize::from(config.inject_sigkill);

    let socket_dir = {
        use std::os::unix::fs::DirBuilderExt;
        let mut created = None;
        for _ in 0..32 {
            let seq = NEXT_SOCKET_SEQ.fetch_add(1, Ordering::Relaxed);
            let entropy = {
                use std::collections::hash_map::RandomState;
                use std::hash::{BuildHasher, Hasher};
                let mut h = RandomState::new().build_hasher();
                h.write_usize(seq);
                h.write_u32(std::process::id());
                h.finish()
            };
            let base_dir = std::env::temp_dir();
            let candidate = {
                let preferred = base_dir.join(format!(
                    "ucc-mode-b-ipc-{}-{seq}-{entropy:08x}",
                    std::process::id()
                ));
                if preferred.join("mode_b.sock").as_os_str().len() < 96 {
                    preferred
                } else {
                    std::path::PathBuf::from("/tmp")
                        .join(format!("ucc-mb-{}-{entropy:08x}", std::process::id()))
                }
            };
            match std::fs::DirBuilder::new().mode(0o700).create(&candidate) {
                Ok(()) => {
                    created = Some(candidate);
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("create socket dir({}): {e}", candidate.display())),
            }
        }
        created.ok_or_else(|| "exhausted socket dir creation attempts".to_owned())?
    };
    let _socket_guard = SocketDirGuard(socket_dir.clone());
    let socket_path = socket_dir.join("mode_b.sock");

    let listener = UnixListener::bind(&socket_path)
        .map_err(|e| format!("bind UnixListener({}): {e}", socket_path.display()))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("set_nonblocking: {e}"))?;

    let mut quotas = LeaseQuotas::default();
    quotas.core_reserved_slots = quotas
        .core_reserved_slots
        .max(total_workers.saturating_mul(2));
    quotas.max_total_leases = quotas.max_total_leases.max(total_workers.saturating_mul(4));
    let harness = Arc::new(M16StandHarness::with_quotas(false, quotas));
    let lease_ttl_ms = (total_workers.saturating_mul(ops) as u64)
        .saturating_mul(4)
        .saturating_add(15_000)
        .min(ucc_contracts::MAX_LEASE_TTL_MS);

    let events = Arc::new(Mutex::new(Vec::<IpcInterleavingEvent>::with_capacity(
        total_workers
            .saturating_mul(ops.saturating_add(2))
            .min(65_536),
    )));
    let per_worker_committed = Arc::new(Mutex::new(BTreeMap::<usize, usize>::new()));
    let abrupt_disconnect_cleanups = Arc::new(AtomicUsize::new(0));
    let sigkill_cleanups = Arc::new(AtomicUsize::new(0));
    let stop_accept = Arc::new(AtomicBool::new(false));
    let (sigkill_ready_tx, sigkill_ready_rx) = mpsc::channel::<u32>();

    let accept_harness = Arc::clone(&harness);
    let accept_events = Arc::clone(&events);
    let accept_committed = Arc::clone(&per_worker_committed);
    let accept_disc = Arc::clone(&abrupt_disconnect_cleanups);
    let accept_kill = Arc::clone(&sigkill_cleanups);
    let accept_stop = Arc::clone(&stop_accept);

    let accept_deadline = Instant::now() + Duration::from_secs(15);
    let accept_handle = thread::spawn(move || {
        let mut conn_handles = Vec::with_capacity(total_workers);
        let mut accepted = 0usize;
        let min_backoff = Duration::from_micros(100);
        let max_backoff = Duration::from_millis(2);
        let mut backoff = min_backoff;
        while accepted < total_workers
            && !accept_stop.load(Ordering::Acquire)
            && Instant::now() < accept_deadline
        {
            match listener.accept() {
                Ok((stream, _addr)) => {
                    backoff = min_backoff;
                    let _ = stream.set_nonblocking(false);
                    accepted += 1;
                    let h = Arc::clone(&accept_harness);
                    let ev = Arc::clone(&accept_events);
                    let cm = Arc::clone(&accept_committed);
                    let dc = Arc::clone(&accept_disc);
                    let sk = Arc::clone(&accept_kill);
                    let tx = sigkill_ready_tx.clone();
                    conn_handles.push(thread::spawn(move || {
                        handle_ipc_connection(stream, h, lease_ttl_ms, ev, cm, dc, sk, tx);
                    }));
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    let remaining = accept_deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    thread::sleep(backoff.min(remaining));
                    backoff = (backoff * 2).min(max_backoff);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        for h in conn_handles {
            let _ = h.join();
        }
    });
    let mut accept_guard = AcceptThreadGuard {
        stop: Arc::clone(&stop_accept),
        handle: Some(accept_handle),
    };

    let mut normal_children: Vec<(usize, ChildGuard)> = Vec::new();
    let mut disconnect_child: Option<ChildGuard> = None;
    let mut sigkill_child: Option<ChildGuard> = None;
    let mut spawned_pids: Vec<u32> = Vec::with_capacity(total_workers);

    let spawn_worker = |worker_id: usize, mode: WorkerBehaviorMode| -> Result<ChildGuard, String> {
        let mut cmd = Command::new(worker_exe);
        cmd.env_clear();
        cmd.args(worker_args)
            .env(ENV_MODE_B_SOCKET, &socket_path)
            .env(ENV_MODE_B_WORKER_ID, worker_id.to_string())
            .env(ENV_MODE_B_WORKER_OPS, ops.to_string())
            .env(ENV_MODE_B_WORKER_MODE, mode.as_str())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd.spawn()
            .map(ChildGuard::new)
            .map_err(|e| format!("spawn worker {worker_id} ({}): {e}", mode.as_str()))
    };

    for worker_id in 0..normal_workers {
        let child = spawn_worker(worker_id, WorkerBehaviorMode::Normal)?;
        spawned_pids.push(child.pid());
        normal_children.push((worker_id, child));
    }

    let mut next_id = normal_workers;
    if config.inject_abrupt_disconnect {
        let child = spawn_worker(next_id, WorkerBehaviorMode::AbruptDisconnect)?;
        spawned_pids.push(child.pid());
        disconnect_child = Some(child);
        next_id += 1;
    }

    if config.inject_sigkill {
        let child = spawn_worker(next_id, WorkerBehaviorMode::SigkillTarget)?;
        spawned_pids.push(child.pid());
        sigkill_child = Some(child);
    }

    if let Some(mut kill_child) = sigkill_child {
        let ready_pid = sigkill_ready_rx
            .recv_timeout(Duration::from_secs(10))
            .map_err(|e| format!("timed out waiting for sigkill worker readiness: {e}"))?;
        if ready_pid != kill_child.pid() {
            return Err(format!(
                "sigkill readiness pid mismatch: expected {}, got {ready_pid}",
                kill_child.pid()
            ));
        }
        // Real OS SIGKILL (Child::kill()) -> kernel tears down child's socket fd.
        kill_child.kill_and_wait()?;
    }

    if let Some(mut disc_child) = disconnect_child {
        disc_child.wait_bounded(Duration::from_secs(10), "disconnect worker")?;
    }

    for (worker_id, mut child) in normal_children {
        child.wait_bounded(
            Duration::from_secs(10),
            &format!("normal worker {worker_id}"),
        )?;
    }

    accept_guard.stop_and_join();

    let committed_map = std::mem::take(
        &mut *per_worker_committed
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
    );
    let witnessed_interleavings =
        std::mem::take(&mut *events.lock().unwrap_or_else(|e| e.into_inner()));
    let mut digest_hasher = Sha256Hasher::new();
    let interleaving_digest_sha256 =
        if serde_json::to_writer(&mut digest_hasher, &witnessed_interleavings).is_ok() {
            digest_to_hex(&digest_hasher.finalize())
        } else {
            sha256_hex(&[])
        };

    let total_committed_ops: usize = committed_map.values().copied().sum();
    let disc_cleanups = abrupt_disconnect_cleanups.load(Ordering::Acquire);
    let kill_cleanups = sigkill_cleanups.load(Ordering::Acquire);
    let all_normal_workers_completed =
        (0..normal_workers).all(|id| committed_map.get(&id).copied().unwrap_or(0) == ops);

    let liveness_ok = all_normal_workers_completed
        && (!config.inject_abrupt_disconnect || disc_cleanups == 1)
        && (!config.inject_sigkill || kill_cleanups == 1);

    Ok(ModeBProcessReport {
        transport: "unix-domain-socket".to_owned(),
        server_pid: std::process::id(),
        spawned_pids,
        per_worker_committed: committed_map,
        total_committed_ops,
        abrupt_disconnect_cleanups: disc_cleanups,
        sigkill_cleanups: kill_cleanups,
        final_active_leases: harness.lease_manager.active_count_dual(
            harness.clock.awake_now().as_nanos(),
            harness.clock.boot_now(),
        ),
        final_temp_profile_reconciled: {
            let snap = harness.state_store.snapshot();
            snap.desired.active_profile_id == snap.desired.base_profile_id
        },
        positive_witness: total_committed_ops >= normal_workers.saturating_mul(ops),
        liveness_ok,
        witnessed_interleavings,
        interleaving_digest_sha256,
    })
}
