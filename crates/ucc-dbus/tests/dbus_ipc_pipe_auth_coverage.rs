// SPDX-License-Identifier: GPL-3.0-or-later
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Deterministic integration coverage tests for `ucc-dbus`:
//! - `named_pipe.rs`: SDDL validation edges, unidentified/pre-read key quotas, worker pool
//!   saturation/timeouts, classification quotas, shutdown/disconnect handling.
//! - `ipc.rs`: fan-profile validation, single-pass `ExecuteActionJSON` & fan-profile dispatch,
//!   parameter validation, error truncation, deadline expiration, backend error propagation.
//! - `auth.rs`: invalid/nonexistent sender UID lookups, deadline-bounded UID lookups,
//!   Polkit cancellation on drop and primary/fallback timeouts.
//! - `interface.rs`: `ExecuteActionJSON` across all offload lanes, privilege escalation,
//!   deadlines, session-bound liveness & disconnect revocation, worker panic recovery,
//!   and direct D-Bus method/auth coverage.

use serde_json::json;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Condvar, Mutex};
use std::time::{Duration, Instant};
use ucc_contracts::{
    ActionErrorCode, ActionId, ActionOutcome, ActionPayload, ActionRequest, CoreCommand,
    ExecuteActionResponseDto, CONTRACT_VERSION,
};
#[cfg(unix)]
use ucc_contracts::{LeaseResource, LeaseScope};
use ucc_dbus::{
    decode_frame, dispatch_json_rpc_with_identity, dispatch_json_rpc_with_identity_and_clock,
    encode_frame, required_access_level, CallerIdentity, DefaultUccdBackend, IpcAccessLevel,
    IpcRequest, IpcResponse, MonotonicClock, NamedPipeConnection, NamedPipeError, NamedPipeServer,
    NamedPipeTransport, PipeAclError, PipeAclPolicy, UccdBackend, MAX_IPC_FRAME_BYTES,
    WINDOWS_NAMED_PIPE_PATH,
};

// ---------------------------------------------------------------------------
// Shared test helpers: controllable monotonic clock & ActionRequest builders
// ---------------------------------------------------------------------------

struct StepClock {
    base: Instant,
    offset_ms: AtomicU64,
}

impl StepClock {
    fn new() -> Self {
        Self {
            base: Instant::now(),
            offset_ms: AtomicU64::new(0),
        }
    }

    fn advance_ms(&self, ms: u64) {
        self.offset_ms.fetch_add(ms, Ordering::SeqCst);
    }
}

impl MonotonicClock for StepClock {
    fn now(&self) -> Instant {
        self.base + Duration::from_millis(self.offset_ms.load(Ordering::SeqCst))
    }
}

fn make_action_request_json(cmd: CoreCommand, deadline_ms: Option<u64>) -> String {
    let payload = ActionPayload::Core(cmd);
    let id = ActionId::new(payload.action_id_str());
    let req = ActionRequest {
        id,
        schema_version: CONTRACT_VERSION,
        idempotency_key: None,
        expected_revision: None,
        deadline_ms,
        payload,
        lease: None,
    };
    serde_json::to_string(&req).expect("serialize ActionRequest")
}

// ===========================================================================
// 1. named_pipe.rs coverage
// ===========================================================================

#[test]
fn pipe_acl_rejects_deny_ace_on_required_sid_and_unsupported_ace_types() {
    // Deny ACE on required SIDs (SY, BA, IU) must be rejected.
    for sid in ["SY", "BA", "IU"] {
        let sddl = format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x0012019b;;;IU)(D;;GA;;;{sid})");
        let err = PipeAclPolicy::parse_and_validate(&sddl).unwrap_err();
        assert!(
            matches!(err, PipeAclError::MalformedAce(ref msg) if msg.contains("deny ACE not permitted")),
            "expected deny ACE error for {sid}, got {err:?}"
        );
    }

    // Unsupported ACE type (e.g. AU / AL / XA) must be rejected.
    let unsupported = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x0012019b;;;IU)(AU;;GA;;;SY)";
    let err = PipeAclPolicy::parse_and_validate(unsupported).unwrap_err();
    assert!(
        matches!(err, PipeAclError::MalformedAce(ref msg) if msg.contains("unsupported ACE type")),
        "expected unsupported ACE type error, got {err:?}"
    );

    // Explicit Deny ACE on non-required SID (WD) is permitted and denies that SID.
    let with_deny_wd = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x0012019b;;;IU)(D;;GA;;;WD)";
    let policy = PipeAclPolicy::parse_and_validate(with_deny_wd).unwrap();
    assert!(policy.denies_or_omits_sid("WD"));
}

#[derive(Clone)]
struct Gate {
    released: Arc<(Mutex<bool>, Condvar)>,
}

impl Gate {
    fn new() -> Self {
        Self {
            released: Arc::new((Mutex::new(false), Condvar::new())),
        }
    }

    fn wait(&self, timeout: Duration) {
        let (lock, cvar) = &*self.released;
        let guard = lock.lock().unwrap();
        if !*guard {
            let _ = cvar.wait_timeout_while(guard, timeout, |released| !*released);
        } else {
            drop(guard);
        }
    }

    fn release(&self) {
        let (lock, cvar) = &*self.released;
        let mut guard = lock.lock().unwrap();
        *guard = true;
        cvar.notify_all();
    }
}

/// Custom `NamedPipeConnection` allowing full control over pre-read identity,
/// pre-read client key, post-read identity, and frame-level synchronization.
struct ScriptedPipeConn {
    pre_caller: Option<CallerIdentity>,
    pre_key: Option<String>,
    use_default_pre_methods: bool,
    caller: Result<CallerIdentity, String>,
    frames: VecDeque<String>,
    outgoing: Arc<Mutex<Vec<String>>>,
    on_first_read_entered: Option<Arc<Barrier>>,
    first_read_gate: Option<Gate>,
    after_first_read_gate: Option<Gate>,
    first_read_done: bool,
    on_pre_read_caller: Option<Arc<AtomicBool>>,
    on_drop: Option<Arc<AtomicBool>>,
}

impl Drop for ScriptedPipeConn {
    fn drop(&mut self) {
        if let Some(ref flag) = self.on_drop {
            flag.store(true, Ordering::SeqCst);
        }
    }
}

impl ScriptedPipeConn {
    fn new(
        pre_caller: Option<CallerIdentity>,
        pre_key: Option<String>,
        caller: CallerIdentity,
        frames: Vec<String>,
    ) -> (Self, Arc<Mutex<Vec<String>>>) {
        let outgoing = Arc::new(Mutex::new(Vec::new()));
        let conn = Self {
            pre_caller,
            pre_key,
            use_default_pre_methods: false,
            caller: Ok(caller),
            frames: VecDeque::from(frames),
            outgoing: Arc::clone(&outgoing),
            on_first_read_entered: None,
            first_read_gate: None,
            after_first_read_gate: None,
            first_read_done: false,
            on_pre_read_caller: None,
            on_drop: None,
        };
        (conn, outgoing)
    }
}

/// Minimal connection that relies on the trait's default `pre_read_caller_identity`
/// and `pre_read_client_key` implementations (covering lines 272-280).
struct DefaultPreReadPipeConn {
    caller: CallerIdentity,
    frames: VecDeque<String>,
    outgoing: Arc<Mutex<Vec<String>>>,
}

impl NamedPipeConnection for DefaultPreReadPipeConn {
    fn caller_identity(&self) -> Result<CallerIdentity, NamedPipeError> {
        Ok(self.caller.clone())
    }

    fn read_frame(&mut self, max_bytes: usize) -> Result<Option<String>, NamedPipeError> {
        let Some(frame) = self.frames.pop_front() else {
            return Ok(None);
        };
        let payload = frame.strip_suffix('\n').unwrap_or(&frame);
        if payload.len() > max_bytes {
            return Err(NamedPipeError::FrameTooLarge {
                actual: payload.len(),
                max: max_bytes,
            });
        }
        Ok(Some(payload.to_string()))
    }

    fn write_frame(&mut self, frame: &str) -> Result<(), NamedPipeError> {
        self.outgoing.lock().unwrap().push(frame.to_string());
        Ok(())
    }
}

impl NamedPipeConnection for ScriptedPipeConn {
    fn caller_identity(&self) -> Result<CallerIdentity, NamedPipeError> {
        self.caller
            .clone()
            .map_err(|msg| NamedPipeError::Io(msg.to_string()))
    }

    fn pre_read_caller_identity(&self) -> Option<CallerIdentity> {
        if let Some(ref flag) = self.on_pre_read_caller {
            flag.store(true, Ordering::SeqCst);
        }
        if self.use_default_pre_methods {
            None
        } else {
            self.pre_caller.clone()
        }
    }

    fn pre_read_client_key(&self) -> Option<String> {
        if self.use_default_pre_methods {
            None
        } else {
            self.pre_key.clone()
        }
    }

    fn read_frame(&mut self, max_bytes: usize) -> Result<Option<String>, NamedPipeError> {
        if !self.first_read_done {
            self.first_read_done = true;
            if let Some(ref barrier) = self.on_first_read_entered {
                barrier.wait();
            }
            if let Some(ref gate) = self.first_read_gate {
                gate.wait(Duration::from_secs(3));
            }
        } else if let Some(ref gate) = self.after_first_read_gate {
            gate.wait(Duration::from_secs(3));
        }
        let Some(frame) = self.frames.pop_front() else {
            return Ok(None);
        };
        let payload = frame.strip_suffix('\n').unwrap_or(&frame);
        if payload.len() > max_bytes {
            return Err(NamedPipeError::FrameTooLarge {
                actual: payload.len(),
                max: max_bytes,
            });
        }
        Ok(Some(payload.to_string()))
    }

    fn write_frame(&mut self, frame: &str) -> Result<(), NamedPipeError> {
        self.outgoing.lock().unwrap().push(frame.to_string());
        Ok(())
    }
}

struct ScriptedTransport<C: NamedPipeConnection> {
    policy: PipeAclPolicy,
    queue: Mutex<VecDeque<C>>,
    shutdown_signaled: AtomicBool,
    accepted_count: Arc<AtomicUsize>,
}

impl<C: NamedPipeConnection> ScriptedTransport<C> {
    fn new(conns: Vec<C>) -> Self {
        Self {
            policy: PipeAclPolicy::default_policy(),
            queue: Mutex::new(VecDeque::from(conns)),
            shutdown_signaled: AtomicBool::new(false),
            accepted_count: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn accepted_count(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.accepted_count)
    }
}

impl<C: NamedPipeConnection + 'static> NamedPipeTransport for ScriptedTransport<C> {
    type Connection = C;

    fn pipe_path(&self) -> &str {
        WINDOWS_NAMED_PIPE_PATH
    }

    fn acl_policy(&self) -> &PipeAclPolicy {
        &self.policy
    }

    fn accept(&self) -> Result<Option<Self::Connection>, NamedPipeError> {
        let next = self.queue.lock().unwrap().pop_front();
        if next.is_some() {
            self.accepted_count.fetch_add(1, Ordering::SeqCst);
        }
        Ok(next)
    }

    fn signal_shutdown(&self) {
        self.shutdown_signaled.store(true, Ordering::SeqCst);
    }
}

fn ping_frame(id: u64) -> String {
    encode_frame(&IpcRequest {
        id,
        method: "GetDeviceName".to_string(),
        params: json!({}),
    })
    .unwrap()
}

#[test]
fn named_pipe_default_pre_read_traits_prepare_listener_and_serve_connection() {
    let out = Arc::new(Mutex::new(Vec::new()));
    let mut conn = DefaultPreReadPipeConn {
        caller: CallerIdentity::interactive("IU:sid:S-1-5-21-100:pid:42"),
        frames: VecDeque::from(vec![ping_frame(1)]),
        outgoing: Arc::clone(&out),
    };
    assert!(conn.pre_read_caller_identity().is_none());
    assert!(conn.pre_read_client_key().is_none());

    let transport = ScriptedTransport::<DefaultPreReadPipeConn>::new(Vec::new());
    let server = NamedPipeServer::new(transport, Arc::new(DefaultUccdBackend::new()))
        .with_worker_limits(1, Duration::from_millis(50), Duration::from_secs(5));

    // Direct `serve_connection` works without a worker permit.
    let (served, rejected) = server.serve_connection(&mut conn).unwrap();
    assert_eq!(served, 1);
    assert_eq!(rejected, 0);
    assert_eq!(out.lock().unwrap().len(), 1);

    // `prepare_listener` succeeds before shutdown and returns Shutdown after shutdown.
    server.prepare_listener().unwrap();
    server.request_shutdown();
    let err = server.prepare_listener().unwrap_err();
    assert!(matches!(err, NamedPipeError::Shutdown));
    assert!(server.transport().shutdown_signaled.load(Ordering::SeqCst));
}

#[test]
fn named_pipe_unidentified_classification_privileged_unprivileged_and_eof_drop() {
    // 1) Unidentified connection with pre_read_key that classifies as privileged (SY).
    let (c_priv, out_priv) = ScriptedPipeConn::new(
        None,
        Some("pid:10".to_string()),
        CallerIdentity::privileged("SY"),
        vec![ping_frame(1)],
    );
    // 2) Unidentified connection with pre_read_key that classifies as unprivileged with `:sid:...`.
    let (c_unpriv, out_unpriv) = ScriptedPipeConn::new(
        None,
        Some("pid:20".to_string()),
        CallerIdentity::interactive("IU:sid:S-1-5-21-999:pid:20:conn:1"),
        vec![ping_frame(2)],
    );
    // 3) Unidentified connection with pre_read_key that hits EOF before any frame (drops Unidentified permit).
    let (c_eof, out_eof) = ScriptedPipeConn::new(
        None,
        Some("pid:30".to_string()),
        CallerIdentity::interactive("IU:sid:S-1-5-21-888:conn:2"),
        Vec::new(),
    );

    let transport = ScriptedTransport::new(vec![c_priv, c_unpriv, c_eof]);
    let server = NamedPipeServer::new(transport, Arc::new(DefaultUccdBackend::new()))
        .with_worker_limits(4, Duration::from_millis(100), Duration::from_secs(5))
        .with_connection_quotas(1, 2, Duration::from_secs(2));

    let stats = server.run_until_shutdown().unwrap();
    assert_eq!(stats.connections_served, 3);
    assert_eq!(stats.requests_served, 2);
    assert_eq!(stats.rejected_frames, 0);
    assert_eq!(out_priv.lock().unwrap().len(), 1);
    assert_eq!(out_unpriv.lock().unwrap().len(), 1);
    assert!(out_eof.lock().unwrap().is_empty());
}

#[test]
fn named_pipe_post_read_classification_enforces_per_client_and_pool_quotas() {
    // Pool: max_workers=4, privileged_reserved=1 => max_unprivileged=3, max_per_unprivileged_client=1.
    // Connection 1 (unidentified, pre_key="pid:1") holds an active unprivileged slot for sid S-1-5-21-777.
    // Connection 2 (unidentified, pre_key="pid:2") reads its first frame and tries to classify as the SAME sid -> per-client quota exceeded!
    let barrier = Arc::new(Barrier::new(2));
    let hold_gate = Gate::new();

    let (mut c1, out1) = ScriptedPipeConn::new(
        None,
        Some("pid:1".to_string()),
        CallerIdentity::interactive("IU:sid:S-1-5-21-777:pid:1"),
        vec![ping_frame(10)],
    );
    c1.after_first_read_gate = Some(hold_gate.clone());

    let c2_gate = Gate::new();
    let (mut c2, out2) = ScriptedPipeConn::new(
        None,
        Some("pid:2".to_string()),
        CallerIdentity::interactive("IU:sid:S-1-5-21-777:pid:2"),
        vec![ping_frame(11)],
    );
    c2.on_first_read_entered = Some(Arc::clone(&barrier));
    c2.first_read_gate = Some(c2_gate.clone());

    let transport = ScriptedTransport::new(vec![c1, c2]);
    let server = Arc::new(
        NamedPipeServer::new(transport, Arc::new(DefaultUccdBackend::new()))
            .with_worker_limits(4, Duration::from_millis(200), Duration::from_secs(5))
            .with_connection_quotas(1, 1, Duration::from_secs(2)),
    );

    let srv = Arc::clone(&server);
    let handle = std::thread::spawn(move || srv.run_until_shutdown().unwrap());

    // Wait until c2 enters read_frame, then wait for c1 to classify and write frame 10
    // before releasing c2 to return its first frame and attempt classification.
    barrier.wait();
    let deadline = Instant::now() + Duration::from_secs(2);
    while out1.lock().unwrap().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    c2_gate.release();
    // Wait until c2 gets its quota rejection response, then release c1.
    while out2.lock().unwrap().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    hold_gate.release();

    let stats = handle.join().unwrap();
    assert_eq!(stats.connections_served, 2);
    assert_eq!(stats.requests_served, 1);
    assert_eq!(stats.rejected_frames, 1);

    let r2: IpcResponse = decode_frame(&out2.lock().unwrap()[0]).unwrap();
    assert!(!r2.ok);
    assert!(
        r2.error
            .as_deref()
            .unwrap_or("")
            .contains("per-client connection quota"),
        "expected per-client quota error, got {:?}",
        r2.error
    );
}

#[test]
fn named_pipe_worker_pool_saturation_drops_pre_identified_keyed_and_unidentified_conns() {
    // max_workers=2, privileged_reserved=1 => max_unprivileged=1, max_per_client=1.
    // Conn 1: unidentified with pre_key="pid:100", blocks in first read.
    //   This saturates max_unprivileged (active_unidentified = 1 == max_unprivileged) AND pre_key "pid:100".
    // Conn 2: pre-identified unprivileged -> hits `active_unprivileged + active_unidentified >= max_unprivileged` (line 639) + drop log with pre_caller (1046).
    // Conn 3: unidentified with pre_key="pid:100" -> hits unidentified quota check + drop log with pre_key (1055).
    // Conn 4: unidentified with pre_key=None -> hits unidentified quota check + drop log without key (1065).
    // Conn 5: pre-identified privileged -> acquires the 1 reserved privileged slot, blocks in first read -> now active_total == max_workers (2).
    // Conn 6: pre-identified privileged -> hits `active_total >= max_workers` (line 629) and waits on cvar until timeout (lines 695-704) then drops!
    let gate = Gate::new();

    let (mut c1, _o1) = ScriptedPipeConn::new(
        None,
        Some("pid:100".to_string()),
        CallerIdentity::interactive("IU:sid:S-1-5-21-1"),
        vec![ping_frame(1)],
    );
    c1.first_read_gate = Some(gate.clone());

    let (c2, o2) = ScriptedPipeConn::new(
        Some(CallerIdentity::interactive("IU:sid:S-1-5-21-2")),
        None,
        CallerIdentity::interactive("IU:sid:S-1-5-21-2"),
        vec![ping_frame(2)],
    );
    let (c3, o3) = ScriptedPipeConn::new(
        None,
        Some("pid:100".to_string()),
        CallerIdentity::interactive("IU:sid:S-1-5-21-3"),
        vec![ping_frame(3)],
    );
    let (c4, o4) = ScriptedPipeConn::new(
        None,
        None,
        CallerIdentity::interactive("IU:sid:S-1-5-21-4"),
        vec![ping_frame(4)],
    );
    let (mut c5, _o5) = ScriptedPipeConn::new(
        Some(CallerIdentity::privileged("BA")),
        None,
        CallerIdentity::privileged("BA"),
        vec![ping_frame(5)],
    );
    c5.first_read_gate = Some(gate.clone());

    let (mut c6, o6) = ScriptedPipeConn::new(
        Some(CallerIdentity::privileged("SY")),
        None,
        CallerIdentity::privileged("SY"),
        vec![ping_frame(6)],
    );
    let c6_dropped = Arc::new(AtomicBool::new(false));
    c6.on_drop = Some(Arc::clone(&c6_dropped));

    let transport = ScriptedTransport::new(vec![c1, c2, c3, c4, c5, c6]);
    let accepted = transport.accepted_count();
    let server = Arc::new(
        NamedPipeServer::new(transport, Arc::new(DefaultUccdBackend::new()))
            .with_worker_limits(2, Duration::from_millis(35), Duration::from_secs(5))
            .with_connection_quotas(1, 1, Duration::from_secs(2)),
    );

    let srv = Arc::clone(&server);
    let gate_release = gate.clone();
    let releaser = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while (accepted.load(Ordering::SeqCst) < 6 || !c6_dropped.load(Ordering::SeqCst))
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            c6_dropped.load(Ordering::SeqCst),
            "c6 must hit its 35ms acquire timeout and be dropped before releasing gate"
        );
        gate_release.release();
    });

    let stats = srv.run_until_shutdown().unwrap();
    releaser.join().unwrap();

    assert_eq!(
        stats.connections_served, 2,
        "only c1 and c5 should be served"
    );
    assert!(o2.lock().unwrap().is_empty());
    assert!(o3.lock().unwrap().is_empty());
    assert!(o4.lock().unwrap().is_empty());
    assert!(o6.lock().unwrap().is_empty());
}

#[test]
fn named_pipe_zero_acquire_timeout_and_pre_read_key_saturation_and_shutdown_in_acquire() {
    // Test 1: max_workers=3, privileged_reserved=0 => max_unprivileged=3, max_per_client=1.
    // c1 (unidentified, pre_key="pid:9") holds pre_key="pid:9" (active_unidentified=1 < 3).
    // c2 (unidentified, pre_key="pid:9") hits `key_active >= max_per_unprivileged_client` (lines 652-656)
    // with `worker_acquire_timeout == Duration::ZERO` (lines 685, 691-693)!
    let gate = Gate::new();
    let (mut c1, o1) = ScriptedPipeConn::new(
        None,
        Some("pid:9".to_string()),
        CallerIdentity::interactive("IU:sid:S-1-5-21-9"),
        vec![ping_frame(1)],
    );
    c1.first_read_gate = Some(gate.clone());

    let (mut c2, o2) = ScriptedPipeConn::new(
        None,
        Some("pid:9".to_string()),
        CallerIdentity::interactive("IU:sid:S-1-5-21-9"),
        vec![ping_frame(2)],
    );
    let c2_dropped = Arc::new(AtomicBool::new(false));
    c2.on_drop = Some(Arc::clone(&c2_dropped));

    let transport = ScriptedTransport::new(vec![c1, c2]);
    let accepted = transport.accepted_count();
    let server = Arc::new(
        NamedPipeServer::new(transport, Arc::new(DefaultUccdBackend::new()))
            .with_worker_limits(3, Duration::ZERO, Duration::from_secs(5))
            .with_connection_quotas(0, 1, Duration::from_secs(2)),
    );

    let g = gate.clone();
    let releaser = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while (accepted.load(Ordering::SeqCst) < 2 || !c2_dropped.load(Ordering::SeqCst))
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            c2_dropped.load(Ordering::SeqCst),
            "c2 must be rejected and dropped before releasing c1"
        );
        g.release();
    });
    let stats = server.run_until_shutdown().unwrap();
    releaser.join().unwrap();

    assert_eq!(stats.connections_served, 1);
    assert_eq!(o1.lock().unwrap().len(), 1);
    assert!(o2.lock().unwrap().is_empty());

    // Test 2: Shutdown requested while accept loop is waiting in `acquire_timeout` (lines 1042-1045).
    let gate2 = Gate::new();
    let (mut s1, _so1) = ScriptedPipeConn::new(
        Some(CallerIdentity::privileged("BA")),
        None,
        CallerIdentity::privileged("BA"),
        vec![ping_frame(1)],
    );
    s1.first_read_gate = Some(gate2.clone());
    let (mut s2, so2) = ScriptedPipeConn::new(
        Some(CallerIdentity::privileged("SY")),
        None,
        CallerIdentity::privileged("SY"),
        vec![ping_frame(2)],
    );
    let s2_pre_read = Arc::new(AtomicBool::new(false));
    s2.on_pre_read_caller = Some(Arc::clone(&s2_pre_read));
    let transport2 = ScriptedTransport::new(vec![s1, s2]);
    let accepted2 = transport2.accepted_count();
    let server2 =
        Arc::new(
            NamedPipeServer::new(transport2, Arc::new(DefaultUccdBackend::new()))
                .with_worker_limits(1, Duration::from_secs(2), Duration::from_secs(5)),
        );
    let srv2 = Arc::clone(&server2);
    let g2 = gate2.clone();
    let acc2 = Arc::clone(&accepted2);
    let killer = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(2);
        while (acc2.load(Ordering::SeqCst) < 2 || !s2_pre_read.load(Ordering::SeqCst))
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            acc2.load(Ordering::SeqCst) >= 2 && s2_pre_read.load(Ordering::SeqCst),
            "s2 must be accepted and enter acquire_worker_permit before shutdown"
        );
        // Yield briefly so the accept loop blocks inside acquire_worker_permit condvar wait.
        std::thread::sleep(Duration::from_millis(10));
        srv2.request_shutdown();
        g2.release();
    });
    let stats2 = server2.run_until_shutdown().unwrap();
    killer.join().unwrap();
    assert_eq!(accepted2.load(Ordering::SeqCst), 2);
    assert_eq!(stats2.connections_served, 1);
    assert!(so2.lock().unwrap().is_empty());
}

#[test]
fn r1_01_idle_timeout_extends_on_valid_activity_and_closes_on_idle() {
    struct DisconnectSpyBackend {
        disconnected: Mutex<Vec<String>>,
    }

    impl UccdBackend for DisconnectSpyBackend {
        fn on_client_disconnected(&self, sender: &str) {
            self.disconnected.lock().unwrap().push(sender.to_string());
        }
    }

    struct ClockedFrame {
        advance_after_write_ms: u64,
        frame: String,
    }

    struct ClockedPipeConn {
        caller: CallerIdentity,
        clock: Arc<StepClock>,
        steps: VecDeque<ClockedFrame>,
        outgoing: Arc<Mutex<Vec<String>>>,
        pending_advance_ms: u64,
    }

    impl NamedPipeConnection for ClockedPipeConn {
        fn caller_identity(&self) -> Result<CallerIdentity, NamedPipeError> {
            Ok(self.caller.clone())
        }

        fn read_frame(&mut self, max_bytes: usize) -> Result<Option<String>, NamedPipeError> {
            let Some(step) = self.steps.pop_front() else {
                return Ok(None);
            };
            self.pending_advance_ms = step.advance_after_write_ms;
            ucc_dbus::named_pipe::parse_single_message_frame(step.frame.as_bytes(), max_bytes)
                .map(Some)
        }

        fn write_frame(&mut self, frame: &str) -> Result<(), NamedPipeError> {
            self.outgoing.lock().unwrap().push(frame.to_string());
            if self.pending_advance_ms > 0 {
                self.clock.advance_ms(self.pending_advance_ms);
                self.pending_advance_ms = 0;
            }
            Ok(())
        }
    }

    // Scenario A: Active session exceeds 300s wall-clock (total 600s) with 200s gaps -> stays alive.
    let clock_a = Arc::new(StepClock::new());
    let out_a = Arc::new(Mutex::new(Vec::new()));
    let mut conn_a = ClockedPipeConn {
        caller: CallerIdentity::interactive("IU:sid:S-1-5-21-101:pid:501:conn:1"),
        clock: Arc::clone(&clock_a),
        steps: VecDeque::from(vec![
            ClockedFrame {
                advance_after_write_ms: 200_000,
                frame: ping_frame(1),
            },
            ClockedFrame {
                advance_after_write_ms: 200_000,
                frame: ping_frame(2),
            },
            ClockedFrame {
                advance_after_write_ms: 200_000,
                frame: ping_frame(3),
            },
            ClockedFrame {
                advance_after_write_ms: 0,
                frame: ping_frame(4),
            },
        ]),
        outgoing: Arc::clone(&out_a),
        pending_advance_ms: 0,
    };
    let backend_a = Arc::new(DisconnectSpyBackend {
        disconnected: Mutex::new(Vec::new()),
    });
    let server_a = NamedPipeServer::new(
        ScriptedTransport::<ClockedPipeConn>::new(Vec::new()),
        backend_a.clone(),
    )
    .with_clock(clock_a)
    .with_worker_limits(4, Duration::from_secs(5), Duration::from_secs(300))
    .with_connection_quotas(1, 4, Duration::from_secs(5));

    let (served_a, rejected_a) = server_a.serve_connection(&mut conn_a).unwrap();
    assert_eq!(
        served_a, 4,
        "active session > 300s wall clock must stay open"
    );
    assert_eq!(rejected_a, 0);
    assert_eq!(out_a.lock().unwrap().len(), 4);

    // Scenario B: Idle gap >= 300s closes connection before next frame and invokes disconnect cleanup.
    let clock_b = Arc::new(StepClock::new());
    let out_b = Arc::new(Mutex::new(Vec::new()));
    let mut conn_b = ClockedPipeConn {
        caller: CallerIdentity::interactive("IU:sid:S-1-5-21-102:pid:502:conn:2"),
        clock: Arc::clone(&clock_b),
        steps: VecDeque::from(vec![
            ClockedFrame {
                advance_after_write_ms: 300_000,
                frame: ping_frame(10),
            },
            ClockedFrame {
                advance_after_write_ms: 0,
                frame: ping_frame(11),
            },
        ]),
        outgoing: Arc::clone(&out_b),
        pending_advance_ms: 0,
    };
    let backend_b = Arc::new(DisconnectSpyBackend {
        disconnected: Mutex::new(Vec::new()),
    });
    let server_b = NamedPipeServer::new(
        ScriptedTransport::<ClockedPipeConn>::new(Vec::new()),
        backend_b.clone(),
    )
    .with_clock(clock_b)
    .with_worker_limits(4, Duration::from_secs(5), Duration::from_secs(300))
    .with_connection_quotas(1, 4, Duration::from_secs(5));

    let (served_b, rejected_b) = server_b.serve_connection(&mut conn_b).unwrap();
    assert_eq!(served_b, 1, "idle connection must close before frame 11");
    assert_eq!(rejected_b, 0);
    assert_eq!(out_b.lock().unwrap().len(), 1);
    assert_eq!(
        *backend_b.disconnected.lock().unwrap(),
        vec!["IU:sid:S-1-5-21-102:pid:502:conn:2".to_string()]
    );

    // Scenario C: Invalid JSON frame does NOT refresh idle/first-frame timeout (5s hard bound).
    let clock_c = Arc::new(StepClock::new());
    let out_c = Arc::new(Mutex::new(Vec::new()));
    let mut conn_c = ClockedPipeConn {
        caller: CallerIdentity::interactive("IU:sid:S-1-5-21-103:pid:503:conn:3"),
        clock: Arc::clone(&clock_c),
        steps: VecDeque::from(vec![
            ClockedFrame {
                advance_after_write_ms: 5_000,
                frame: "{not-valid-json\n".to_string(),
            },
            ClockedFrame {
                advance_after_write_ms: 0,
                frame: ping_frame(20),
            },
        ]),
        outgoing: Arc::clone(&out_c),
        pending_advance_ms: 0,
    };
    let server_c = NamedPipeServer::new(
        ScriptedTransport::<ClockedPipeConn>::new(Vec::new()),
        Arc::new(DefaultUccdBackend::new()),
    )
    .with_clock(clock_c)
    .with_worker_limits(4, Duration::from_secs(5), Duration::from_secs(300))
    .with_connection_quotas(1, 4, Duration::from_secs(5));

    let (served_c, rejected_c) = server_c.serve_connection(&mut conn_c).unwrap();
    assert_eq!(
        served_c, 0,
        "first_frame_timeout must remain enforced after invalid frame"
    );
    assert_eq!(rejected_c, 1);
}

#[test]
fn r10_a2_001_closes_connection_when_caller_identity_changes_between_frames() {
    struct DisconnectSpyBackend {
        disconnected: Mutex<Vec<String>>,
    }

    impl UccdBackend for DisconnectSpyBackend {
        fn on_client_disconnected(&self, sender: &str) {
            self.disconnected.lock().unwrap().push(sender.to_string());
        }
    }

    struct ShiftingIdentityConn {
        identities: Mutex<VecDeque<CallerIdentity>>,
        frames: VecDeque<String>,
        outgoing: Arc<Mutex<Vec<String>>>,
    }

    impl NamedPipeConnection for ShiftingIdentityConn {
        fn caller_identity(&self) -> Result<CallerIdentity, NamedPipeError> {
            self.identities
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| NamedPipeError::Io("no identity configured".to_string()))
        }

        fn read_frame(&mut self, max_bytes: usize) -> Result<Option<String>, NamedPipeError> {
            let Some(frame) = self.frames.pop_front() else {
                return Ok(None);
            };
            ucc_dbus::named_pipe::parse_single_message_frame(frame.as_bytes(), max_bytes).map(Some)
        }

        fn write_frame(&mut self, frame: &str) -> Result<(), NamedPipeError> {
            self.outgoing.lock().unwrap().push(frame.to_string());
            Ok(())
        }
    }

    let initial_id = CallerIdentity::interactive("IU:sid:S-1-5-21-100:pid:4242:conn:7");
    let escalated_id = CallerIdentity::privileged("BA:sid:S-1-5-21-500:pid:4242:conn:7");
    let priv_frame = encode_frame(&IpcRequest {
        id: 2,
        method: "SetChargeEndThreshold".to_string(),
        params: json!({ "value": 80 }),
    })
    .unwrap();
    let out = Arc::new(Mutex::new(Vec::new()));
    let mut conn = ShiftingIdentityConn {
        identities: Mutex::new(VecDeque::from(vec![initial_id.clone(), escalated_id])),
        frames: VecDeque::from(vec![ping_frame(1), priv_frame]),
        outgoing: Arc::clone(&out),
    };
    let backend = Arc::new(DisconnectSpyBackend {
        disconnected: Mutex::new(Vec::new()),
    });
    let server = NamedPipeServer::new(
        ScriptedTransport::<ShiftingIdentityConn>::new(Vec::new()),
        backend.clone(),
    );

    let err = server
        .serve_connection(&mut conn)
        .expect_err("identity change between frames must close connection with error");
    assert!(
        matches!(err, NamedPipeError::Io(ref msg) if msg.contains("caller identity changed between frames")),
        "unexpected error: {err:?}"
    );
    // Only frame 1 received a response; frame 2 was never dispatched.
    assert_eq!(out.lock().unwrap().len(), 1);
    let r1: IpcResponse = decode_frame(&out.lock().unwrap()[0]).unwrap();
    assert!(r1.ok);
    assert_eq!(r1.id, 1);
    assert_eq!(
        *backend.disconnected.lock().unwrap(),
        vec![initial_id.principal]
    );
}

// ===========================================================================
// 2. ipc.rs coverage
// ===========================================================================

struct ErrorAndActionBackend {
    fail_telemetry: bool,
    last_action_deadline_present: Mutex<Option<bool>>,
    last_lightbar_dnd: Mutex<Option<bool>>,
}

impl ErrorAndActionBackend {
    fn new(fail_telemetry: bool) -> Self {
        Self {
            fail_telemetry,
            last_action_deadline_present: Mutex::new(None),
            last_lightbar_dnd: Mutex::new(None),
        }
    }
}

impl UccdBackend for ErrorAndActionBackend {
    fn trigger_lightbar_notification(&self, dnd_active: bool) -> bool {
        *self.last_lightbar_dnd.lock().unwrap() = Some(dnd_active);
        true
    }

    fn set_sensor_data_collection_status(&self, _status: bool) -> Result<(), String> {
        if self.fail_telemetry {
            Err("sensor collection write failed".to_string())
        } else {
            Ok(())
        }
    }

    fn set_dgpu_d0_metrics(&self, _status: bool) -> Result<(), String> {
        if self.fail_telemetry {
            Err("dgpu d0 metrics write failed".to_string())
        } else {
            Ok(())
        }
    }

    fn set_monitor_history_horizon(&self, _seconds: i32) -> Result<(), String> {
        if self.fail_telemetry {
            Err("monitor horizon write failed".to_string())
        } else {
            Ok(())
        }
    }

    fn execute_action_json_with_deadline(
        &self,
        _request_json: &str,
        _caller_id: &str,
        _caller_uid: Option<u32>,
        _granted_privilege: ucc_contracts::PrivilegeLevel,
        _is_named_pipe: bool,
        deadline: Option<Instant>,
        _remaining_budget: Option<Duration>,
    ) -> String {
        *self.last_action_deadline_present.lock().unwrap() = Some(deadline.is_some());
        let dto = ExecuteActionResponseDto {
            contract_version: CONTRACT_VERSION,
            correlation_id: 7,
            outcome: ActionOutcome::Applied {
                generation: 1,
                data: json!({"status": "ok"}),
            },
        };
        serde_json::to_string(&dto).unwrap()
    }
}

#[test]
fn ipc_validate_fan_profile_pump_table_and_required_access_level_edges() {
    // Deeply nested JSON (> 16 levels) hits line 388.
    let deep = format!("{}{}", "[".repeat(20), "]".repeat(20));
    let deep_err = ucc_dbus::ipc::validate_fan_profile_pump_table(&deep).unwrap_err();
    assert!(deep_err.contains("depth"), "got: {deep_err}");

    // Malformed JSON is rejected by check_json_depth before serde_json parsing.
    let bad_err = ucc_dbus::ipc::validate_fan_profile_pump_table("{not-valid").unwrap_err();
    assert!(
        bad_err.contains("invalid fan profile JSON")
            || bad_err.contains("Unterminated string or bracket in JSON"),
        "got: {bad_err}"
    );

    // required_access_level edges:
    assert_eq!(
        required_access_level(&IpcRequest {
            id: 1,
            method: "SetWaterCoolerAutoControl".to_string(),
            params: json!({ "enabled": true }),
        }),
        Some(IpcAccessLevel::Control)
    );
    assert_eq!(
        required_access_level(&IpcRequest {
            id: 2,
            method: "EnableWaterCooler".to_string(),
            params: json!({ "enable": true }),
        }),
        Some(IpcAccessLevel::Control)
    );
    assert_eq!(
        required_access_level(&IpcRequest {
            id: 3,
            method: "ApplyFanProfiles".to_string(),
            params: json!({ "fan_profiles_json": r#"{"tableCPU":[{"temp":40,"speed":30}]}"# }),
        }),
        Some(IpcAccessLevel::Control)
    );
    assert_eq!(
        required_access_level(&IpcRequest {
            id: 4,
            method: "ApplyFanProfiles".to_string(),
            params: json!({ "fanProfilesJson": r#"{"tablePump":[{"temp":40,"speed":2}]}"# }),
        }),
        Some(IpcAccessLevel::ManageHardware)
    );
    let oversized_action = "x".repeat(MAX_IPC_FRAME_BYTES + 16);
    assert_eq!(
        required_access_level(&IpcRequest {
            id: 5,
            method: "ExecuteActionJSON".to_string(),
            params: json!({ "requestJson": oversized_action }),
        }),
        Some(IpcAccessLevel::ManageHardware)
    );
}

#[test]
fn ipc_single_pass_fan_profiles_and_execute_action_json_edges() {
    let backend = ErrorAndActionBackend::new(false);
    let iu = CallerIdentity::interactive("IU:pid:500");
    let ba = CallerIdentity::privileged("BA:pid:10");

    // ApplyFanProfiles snake_case param: Control tier allowed for IU, ManageHardware denied for IU,
    // allowed for BA, and invalid pump speed > 3 rejected even for BA.
    let safe_fan = r#"{"tableCPU":[{"temp":40,"speed":35}]}"#;
    let r_safe = dispatch_json_rpc_with_identity(
        &backend,
        &IpcRequest {
            id: 1,
            method: "ApplyFanProfiles".to_string(),
            params: json!({ "fan_profiles_json": safe_fan }),
        },
        &iu,
    );
    assert!(r_safe.ok);

    let priv_fan = r#"{"tablePump":[{"temp":40,"speed":2}]}"#;
    let r_denied = dispatch_json_rpc_with_identity(
        &backend,
        &IpcRequest {
            id: 2,
            method: "ApplyFanProfiles".to_string(),
            params: json!({ "fan_profiles_json": priv_fan }),
        },
        &iu,
    );
    assert!(!r_denied.ok);
    assert!(r_denied.error.unwrap().contains("authorization denied"));

    let r_priv_ok = dispatch_json_rpc_with_identity(
        &backend,
        &IpcRequest {
            id: 3,
            method: "ApplyFanProfiles".to_string(),
            params: json!({ "fan_profiles_json": priv_fan }),
        },
        &ba,
    );
    assert!(r_priv_ok.ok);

    let bad_pump = r#"{"tablePump":[{"temp":40,"speed":4}]}"#;
    let r_bad_pump = dispatch_json_rpc_with_identity(
        &backend,
        &IpcRequest {
            id: 4,
            method: "ApplyFanProfiles".to_string(),
            params: json!({ "fanProfilesJson": bad_pump }),
        },
        &ba,
    );
    assert!(!r_bad_pump.ok);

    // SaveCustomFanProfile and SetFanProfile single-pass paths
    let r_save_ok = dispatch_json_rpc_with_identity(
        &backend,
        &IpcRequest {
            id: 5,
            method: "SaveCustomFanProfile".to_string(),
            params: json!({ "id": "p1", "name": "Quiet", "json": safe_fan }),
        },
        &iu,
    );
    assert!(r_save_ok.ok);
    let r_save_bad = dispatch_json_rpc_with_identity(
        &backend,
        &IpcRequest {
            id: 6,
            method: "SaveCustomFanProfile".to_string(),
            params: json!({ "id": "p1", "name": "Bad", "json": bad_pump }),
        },
        &ba,
    );
    assert!(!r_save_bad.ok);
    let r_set_ok = dispatch_json_rpc_with_identity(
        &backend,
        &IpcRequest {
            id: 7,
            method: "SetFanProfile".to_string(),
            params: json!({ "name": "Quiet", "json": safe_fan }),
        },
        &iu,
    );
    assert!(r_set_ok.ok);

    // ExecuteActionJSON: missing param returns structured DTO rejection for IU and BA
    for (id, caller) in [(10, &iu), (11, &ba)] {
        let missing = dispatch_json_rpc_with_identity(
            &backend,
            &IpcRequest {
                id,
                method: "ExecuteActionJSON".to_string(),
                params: json!({}),
            },
            caller,
        );
        assert!(missing.ok);
        let dto: ExecuteActionResponseDto =
            serde_json::from_str(missing.result.as_ref().unwrap().as_str().unwrap()).unwrap();
        match dto.outcome {
            ActionOutcome::Rejected(err) => {
                assert_eq!(err.code, ActionErrorCode::ValidationError);
                assert!(err.message.contains("missing string param"));
            }
            other => panic!("expected Rejected outcome, got {other:?}"),
        }
    }

    // ExecuteActionJSON: oversized payload returns structured DTO rejection for IU and BA
    let huge = "a".repeat(MAX_IPC_FRAME_BYTES + 32);
    for (id, caller) in [(12, &iu), (13, &ba)] {
        let oversized = dispatch_json_rpc_with_identity(
            &backend,
            &IpcRequest {
                id,
                method: "ExecuteActionJSON".to_string(),
                params: json!({ "requestJson": huge }),
            },
            caller,
        );
        assert!(oversized.ok);
        let dto: ExecuteActionResponseDto =
            serde_json::from_str(oversized.result.as_ref().unwrap().as_str().unwrap()).unwrap();
        match dto.outcome {
            ActionOutcome::Rejected(err) => {
                assert_eq!(err.code, ActionErrorCode::ValidationError);
                assert!(err.message.contains("exceeds payload limit"));
            }
            other => panic!("expected Rejected outcome, got {other:?}"),
        }
    }

    // ExecuteActionJSON: ManagePluginReserved -> UnsupportedInVersion DTO for both IU and BA
    let plugin_json = make_action_request_json(
        CoreCommand::ManagePluginReserved {
            plugin_id: "demo".to_string(),
        },
        None,
    );
    for caller in [&iu, &ba] {
        let resp = dispatch_json_rpc_with_identity(
            &backend,
            &IpcRequest {
                id: 14,
                method: "ExecuteActionJSON".to_string(),
                params: json!({ "requestJson": plugin_json }),
            },
            caller,
        );
        assert!(resp.ok);
        let dto: ExecuteActionResponseDto =
            serde_json::from_str(resp.result.unwrap().as_str().unwrap()).unwrap();
        assert!(matches!(
            dto.outcome,
            ActionOutcome::Rejected(err) if err.code == ActionErrorCode::UnsupportedInVersion
        ));
    }

    // ExecuteActionJSON: malformed JSON for IU (denied) and BA with >256-byte error message (truncated)
    let malformed_long = format!(r#"{{"unknown_{}":"x"}}"#, "é".repeat(200));
    let mal_iu = dispatch_json_rpc_with_identity(
        &backend,
        &IpcRequest {
            id: 15,
            method: "ExecuteActionJSON".to_string(),
            params: json!({ "requestJson": malformed_long }),
        },
        &iu,
    );
    assert!(mal_iu.ok);
    let dto_mal_iu: ExecuteActionResponseDto =
        serde_json::from_str(mal_iu.result.unwrap().as_str().unwrap()).unwrap();
    match dto_mal_iu.outcome {
        ActionOutcome::Rejected(err) => {
            assert_eq!(err.code, ActionErrorCode::ValidationError);
            assert!(err.message.len() <= 256);
        }
        other => panic!("expected Rejected, got {other:?}"),
    }

    let mal_ba = dispatch_json_rpc_with_identity(
        &backend,
        &IpcRequest {
            id: 16,
            method: "ExecuteActionJSON".to_string(),
            params: json!({ "requestJson": malformed_long }),
        },
        &ba,
    );
    assert!(mal_ba.ok);
    let dto_mal: ExecuteActionResponseDto =
        serde_json::from_str(mal_ba.result.unwrap().as_str().unwrap()).unwrap();
    match dto_mal.outcome {
        ActionOutcome::Rejected(err) => assert!(err.message.len() <= 256),
        other => panic!("expected Rejected, got {other:?}"),
    }

    // ExecuteActionJSON: ApplyProfile privilege escalation (ManageHardware vs Control)
    let priv_profile_action = make_action_request_json(
        CoreCommand::ApplyProfile {
            profile_json: r#"{"odmPowerLimits":{"tdpValues":[45,55,65]}}"#.to_string(),
        },
        None,
    );
    let esc_iu = dispatch_json_rpc_with_identity(
        &backend,
        &IpcRequest {
            id: 17,
            method: "ExecuteActionJSON".to_string(),
            params: json!({ "requestJson": priv_profile_action }),
        },
        &iu,
    );
    assert!(esc_iu.ok);
    let dto_esc_iu: ExecuteActionResponseDto =
        serde_json::from_str(esc_iu.result.unwrap().as_str().unwrap()).unwrap();
    match dto_esc_iu.outcome {
        ActionOutcome::Rejected(err) => {
            assert_eq!(err.code, ActionErrorCode::AuthDenied);
            assert!(err.message.contains("authorization denied"));
        }
        other => panic!("expected Rejected, got {other:?}"),
    }

    let benign_profile_action = make_action_request_json(
        CoreCommand::SaveCustomProfile {
            profile_json: r#"{"id":"quiet","name":"Quiet","fan":{"useControl":true}}"#.to_string(),
        },
        None,
    );
    let benign_iu = dispatch_json_rpc_with_identity(
        &backend,
        &IpcRequest {
            id: 18,
            method: "ExecuteActionJSON".to_string(),
            params: json!({ "requestJson": benign_profile_action }),
        },
        &iu,
    );
    assert!(benign_iu.ok);

    // ExecuteActionJSON: expired deadline via StepClock -> CancelledBeforeExecution
    let clock = StepClock::new();
    let ingress_now = clock.now();
    clock.advance_ms(500);
    let timed_action =
        make_action_request_json(CoreCommand::SetDisplayBrightness { percent: 50 }, Some(100));
    let expired_resp = dispatch_json_rpc_with_identity_and_clock(
        &backend,
        &IpcRequest {
            id: 19,
            method: "ExecuteActionJSON".to_string(),
            params: json!({ "requestJson": timed_action }),
        },
        &iu,
        &clock,
        ingress_now,
    );
    assert!(expired_resp.ok);
    let dto_exp: ExecuteActionResponseDto =
        serde_json::from_str(expired_resp.result.unwrap().as_str().unwrap()).unwrap();
    assert!(matches!(
        dto_exp.outcome,
        ActionOutcome::CancelledBeforeExecution
    ));
}

#[test]
fn ipc_param_validation_and_telemetry_error_propagation() {
    let ok_backend = ErrorAndActionBackend::new(false);
    let err_backend = ErrorAndActionBackend::new(true);
    let iu = CallerIdentity::interactive("IU:pid:600");
    let ba = CallerIdentity::privileged("BA:pid:1");

    // SetDisplayRefreshRate: identifier > 64 bytes
    let long_display = "D".repeat(80);
    let r_disp = dispatch_json_rpc_with_identity(
        &ok_backend,
        &IpcRequest {
            id: 1,
            method: "SetDisplayRefreshRate".to_string(),
            params: json!({ "display": long_display, "refreshRate": 60 }),
        },
        &iu,
    );
    assert!(!r_disp.ok);

    // TriggerLightbarNotification: missing param, camelCase, snake_case
    let r_lb_miss = dispatch_json_rpc_with_identity(
        &ok_backend,
        &IpcRequest {
            id: 2,
            method: "TriggerLightbarNotification".to_string(),
            params: json!({}),
        },
        &iu,
    );
    assert!(!r_lb_miss.ok);
    let r_lb_camel = dispatch_json_rpc_with_identity(
        &ok_backend,
        &IpcRequest {
            id: 3,
            method: "TriggerLightbarNotification".to_string(),
            params: json!({ "dndActive": true }),
        },
        &iu,
    );
    assert!(r_lb_camel.ok);
    assert_eq!(*ok_backend.last_lightbar_dnd.lock().unwrap(), Some(true));
    let r_lb_snake = dispatch_json_rpc_with_identity(
        &ok_backend,
        &IpcRequest {
            id: 4,
            method: "TriggerLightbarNotification".to_string(),
            params: json!({ "dnd_active": false }),
        },
        &iu,
    );
    assert!(r_lb_snake.ok);
    assert_eq!(*ok_backend.last_lightbar_dnd.lock().unwrap(), Some(false));

    // Telemetry setters: Ok(()) and Err(...)
    for (method, params) in [
        ("SetSensorDataCollectionStatus", json!({ "status": true })),
        ("SetDGpuD0Metrics", json!({ "status": true })),
        ("SetMonitorHistoryHorizon", json!({ "seconds": 300 })),
    ] {
        let req = IpcRequest {
            id: 5,
            method: method.to_string(),
            params,
        };
        assert!(dispatch_json_rpc_with_identity(&ok_backend, &req, &iu).ok);
        let failed = dispatch_json_rpc_with_identity(&err_backend, &req, &iu);
        assert!(!failed.ok);
        assert!(failed.error.unwrap().contains("failed"));
    }

    // SetChargeEndThreshold out of range
    let r_end = dispatch_json_rpc_with_identity(
        &ok_backend,
        &IpcRequest {
            id: 6,
            method: "SetChargeEndThreshold".to_string(),
            params: json!({ "value": 15 }),
        },
        &ba,
    );
    assert!(!r_end.ok);
    assert!(r_end.error.unwrap().contains("out of range"));

    // SetHotkeyAction: 'firmware' only valid for 'mode_button'
    let r_hk = dispatch_json_rpc_with_identity(
        &ok_backend,
        &IpcRequest {
            id: 7,
            method: "SetHotkeyAction".to_string(),
            params: json!({ "key": ucc_core::VALID_HOTKEY_IDS.iter().copied().find(|k| *k != "mode_button").unwrap(), "action": "firmware" }),
        },
        &ba,
    );
    assert!(!r_hk.ok);
    assert!(r_hk.error.unwrap().contains("only valid for 'mode_button'"));
}

// ===========================================================================
// 3 & 4. auth.rs and interface.rs D-Bus integration coverage (Unix)
// ===========================================================================

#[cfg(unix)]
mod dbus_and_auth_tests {
    use super::*;
    use std::collections::HashMap;
    use std::future::Future;
    use std::io::{BufRead, BufReader};
    use std::pin::Pin;
    use std::process::{Child, Command, Stdio};
    use ucc_dbus::{
        register_uccd_service, AllowAllAuthorizer, AuthAction, Authorizer, DenyAllAuthorizer,
        PolkitAuthorizer, TrackingAuthorizer, UccdInterface, UccdLegacyInterface, UccdProxy,
        DBUS_PATH,
    };
    use zbus::connection::Builder;
    use zbus::zvariant::OwnedValue;

    struct PrivateDbusDaemon {
        child: Child,
        address: String,
    }

    impl PrivateDbusDaemon {
        async fn spawn() -> Self {
            let child = Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("dbus-daemon must be installed");
            let mut daemon = Self {
                child,
                address: String::new(),
            };
            let stdout = daemon.child.stdout.take().expect("piped stdout");
            let line = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                tokio::task::spawn_blocking(move || {
                    let mut reader = BufReader::new(stdout);
                    let mut line = String::new();
                    reader
                        .read_line(&mut line)
                        .expect("read dbus-daemon address");
                    line
                }),
            )
            .await
            .expect("timed out reading dbus-daemon address")
            .expect("dbus-daemon address reader panicked");
            let address = line.trim().to_string();
            assert!(!address.is_empty());
            daemon.address = address;
            daemon
        }
    }

    impl Drop for PrivateDbusDaemon {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    static BUS_COUNTER: AtomicUsize = AtomicUsize::new(1);

    fn unique_bus_name(tag: &str) -> String {
        let n = BUS_COUNTER.fetch_add(1, Ordering::SeqCst);
        format!("org.test.uccd.cov_{tag}_{}_{n}", std::process::id())
    }

    // ---- Mock Polkit authorities for auth.rs edge cases ----

    #[derive(Clone, Copy)]
    enum PolkitBehavior {
        HangThenCancelOk,
        HangThenCancelErr,
        PrimaryUnknownFallbackHang,
    }

    struct MockEdgePolkitAuthority {
        behavior: PolkitBehavior,
        cancel_calls: Arc<AtomicUsize>,
        check_entered: Arc<tokio::sync::Notify>,
    }

    #[derive(Debug, zbus::DBusError)]
    #[zbus(prefix = "org.freedesktop.PolicyKit1.Error")]
    enum MockPolkitError {
        NotFound(String),
    }

    #[zbus::interface(name = "org.freedesktop.PolicyKit1.Authority")]
    impl MockEdgePolkitAuthority {
        async fn check_authorization(
            &self,
            _subject: (String, HashMap<String, OwnedValue>),
            action_id: String,
            _details: HashMap<String, String>,
            _flags: u32,
            _cancellation_id: String,
        ) -> Result<(bool, bool, HashMap<String, String>), MockPolkitError> {
            match self.behavior {
                PolkitBehavior::HangThenCancelOk | PolkitBehavior::HangThenCancelErr => {
                    self.check_entered.notify_waiters();
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    Ok((false, false, HashMap::new()))
                }
                PolkitBehavior::PrimaryUnknownFallbackHang => {
                    if action_id.starts_with("com.uniwill.") {
                        return Err(MockPolkitError::NotFound(
                            "Action com.uniwill.uccd.read is not registered".to_string(),
                        ));
                    }
                    self.check_entered.notify_waiters();
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    Ok((false, false, HashMap::new()))
                }
            }
        }

        async fn cancel_check_authorization(
            &self,
            _cancellation_id: String,
        ) -> zbus::fdo::Result<()> {
            self.cancel_calls.fetch_add(1, Ordering::SeqCst);
            match self.behavior {
                PolkitBehavior::HangThenCancelErr => {
                    Err(zbus::fdo::Error::Failed("cancel rejected".to_string()))
                }
                PolkitBehavior::HangThenCancelOk | PolkitBehavior::PrimaryUnknownFallbackHang => {
                    Ok(())
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auth_invalid_and_unknown_sender_and_cancel_guard_on_drop() {
        let daemon = PrivateDbusDaemon::spawn().await;
        let cancel_calls = Arc::new(AtomicUsize::new(0));
        let check_entered = Arc::new(tokio::sync::Notify::new());

        let _auth_conn = Builder::address(daemon.address.as_str())
            .unwrap()
            .name("org.freedesktop.PolicyKit1")
            .unwrap()
            .serve_at(
                "/org/freedesktop/PolicyKit1/Authority",
                MockEdgePolkitAuthority {
                    behavior: PolkitBehavior::HangThenCancelOk,
                    cancel_calls: Arc::clone(&cancel_calls),
                    check_entered: Arc::clone(&check_entered),
                },
            )
            .unwrap()
            .build()
            .await
            .unwrap();

        let caller_conn = Builder::address(daemon.address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        let unique = caller_conn.unique_name().unwrap().as_str().to_string();
        let auth = PolkitAuthorizer::new();

        // Invalid bus name -> BusName::try_from fails (auth.rs 218-221, 781).
        assert!(
            !auth
                .check_auth(
                    &caller_conn,
                    Some("not a valid bus name!!"),
                    AuthAction::Read
                )
                .await
        );

        // Well-formed but nonexistent unique bus name -> GetConnectionUnixUser MethodError (auth.rs 299-305, 781).
        assert!(
            !auth
                .check_auth(&caller_conn, Some(":1.999999"), AuthAction::Read)
                .await
        );

        // Drop in-flight check_auth future -> triggers PolkitCancelGuard::drop -> cancel_check_authorization (auth.rs 891-897).
        let conn_clone = caller_conn.clone();
        let unique_clone = unique.clone();
        let entered = Arc::clone(&check_entered);
        let entered_fut = entered.notified();
        tokio::pin!(entered_fut);
        entered_fut.as_mut().enable();
        let handle = tokio::spawn(async move {
            let a = PolkitAuthorizer::new();
            a.check_auth(&conn_clone, Some(&unique_clone), AuthAction::Read)
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), entered_fut)
            .await
            .expect("in-flight Polkit check must enter CheckAuthorization");
        handle.abort();
        let _ = handle.await;

        let deadline = Instant::now() + Duration::from_secs(2);
        while cancel_calls.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            cancel_calls.load(Ordering::SeqCst) >= 1,
            "dropping in-flight Polkit check must send CancelCheckAuthorization"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auth_polkit_cancel_guard_handles_cancel_method_error_and_primary_timeout() {
        let daemon = PrivateDbusDaemon::spawn().await;
        let cancel_calls = Arc::new(AtomicUsize::new(0));
        let check_entered = Arc::new(tokio::sync::Notify::new());

        let _auth_conn = Builder::address(daemon.address.as_str())
            .unwrap()
            .name("org.freedesktop.PolicyKit1")
            .unwrap()
            .serve_at(
                "/org/freedesktop/PolicyKit1/Authority",
                MockEdgePolkitAuthority {
                    behavior: PolkitBehavior::HangThenCancelErr,
                    cancel_calls: Arc::clone(&cancel_calls),
                    check_entered: Arc::clone(&check_entered),
                },
            )
            .unwrap()
            .build()
            .await
            .unwrap();

        let caller_conn = Builder::address(daemon.address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        let unique = caller_conn.unique_name().unwrap().as_str().to_string();

        // 1) Abort in-flight check where CancelCheckAuthorization returns MethodError (auth.rs 898).
        let conn_clone = caller_conn.clone();
        let unique_clone = unique.clone();
        let entered = Arc::clone(&check_entered);
        let entered_fut = entered.notified();
        tokio::pin!(entered_fut);
        entered_fut.as_mut().enable();
        let handle = tokio::spawn(async move {
            let a = PolkitAuthorizer::new();
            a.check_auth(&conn_clone, Some(&unique_clone), AuthAction::Read)
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), entered_fut)
            .await
            .expect("in-flight Polkit check must enter CheckAuthorization");
        handle.abort();
        let _ = handle.await;

        let dl = Instant::now() + Duration::from_secs(2);
        while cancel_calls.load(Ordering::SeqCst) == 0 && Instant::now() < dl {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(cancel_calls.load(Ordering::SeqCst) >= 1);

        // 2) Let primary Read check hit its 5s timeout -> calls CancelCheckAuthorization returning MethodError (auth.rs 961-965).
        let auth = PolkitAuthorizer::new();
        let res = auth
            .check_auth(&caller_conn, Some(&unique), AuthAction::Read)
            .await;
        assert!(!res, "timed-out primary Polkit check must deny");
        assert!(cancel_calls.load(Ordering::SeqCst) >= 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auth_polkit_fallback_timeout_cancels_legacy_check() {
        let daemon = PrivateDbusDaemon::spawn().await;
        let cancel_calls = Arc::new(AtomicUsize::new(0));
        let check_entered = Arc::new(tokio::sync::Notify::new());

        let _auth_conn = Builder::address(daemon.address.as_str())
            .unwrap()
            .name("org.freedesktop.PolicyKit1")
            .unwrap()
            .serve_at(
                "/org/freedesktop/PolicyKit1/Authority",
                MockEdgePolkitAuthority {
                    behavior: PolkitBehavior::PrimaryUnknownFallbackHang,
                    cancel_calls: Arc::clone(&cancel_calls),
                    check_entered: Arc::clone(&check_entered),
                },
            )
            .unwrap()
            .build()
            .await
            .unwrap();

        let caller_conn = Builder::address(daemon.address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        let unique = caller_conn.unique_name().unwrap().as_str().to_string();

        let auth = PolkitAuthorizer::new();
        let res = auth
            .check_auth(&caller_conn, Some(&unique), AuthAction::Read)
            .await;
        assert!(!res, "timed-out fallback Polkit check must deny");
        assert!(
            cancel_calls.load(Ordering::SeqCst) >= 1,
            "fallback timeout must invoke CancelCheckAuthorization"
        );
    }

    // ---- Custom authorizer & backend for interface.rs coverage ----

    struct ClockAdvancingAuthorizer {
        clock: Arc<StepClock>,
        advance_on_action: Option<(AuthAction, u64)>,
        sleep_on_non_read: Option<Duration>,
        allow_non_read: bool,
    }

    impl Authorizer for ClockAdvancingAuthorizer {
        fn check_auth<'a>(
            &'a self,
            _conn: &'a zbus::Connection,
            _sender: Option<&'a str>,
            action: AuthAction,
        ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
            let clock = Arc::clone(&self.clock);
            let advance = self.advance_on_action;
            let sleep = self.sleep_on_non_read;
            let allow_non_read = self.allow_non_read;
            Box::pin(async move {
                if let Some((target, ms)) = advance {
                    if target == action {
                        clock.advance_ms(ms);
                    }
                }
                if action != AuthAction::Read {
                    if let Some(dur) = sleep {
                        tokio::time::sleep(dur).await;
                    }
                    return allow_non_read;
                }
                true
            })
        }
    }

    struct InterfaceCoverageBackend {
        panic_on_action: AtomicBool,
        block_action: AtomicBool,
        action_entered: Arc<tokio::sync::Notify>,
        action_entered_count: AtomicUsize,
        action_gate: Arc<tokio::sync::Notify>,
        action_released: AtomicBool,
        revoked_senders: Mutex<Vec<String>>,
        executed_actions: Mutex<Vec<(String, String)>>,
        lightbar_calls: AtomicUsize,
        dgpu_d0_calls: AtomicUsize,
        wc_auto_calls: AtomicUsize,
    }

    impl InterfaceCoverageBackend {
        fn new() -> Self {
            Self {
                panic_on_action: AtomicBool::new(false),
                block_action: AtomicBool::new(false),
                action_entered: Arc::new(tokio::sync::Notify::new()),
                action_entered_count: AtomicUsize::new(0),
                action_gate: Arc::new(tokio::sync::Notify::new()),
                action_released: AtomicBool::new(false),
                revoked_senders: Mutex::new(Vec::new()),
                executed_actions: Mutex::new(Vec::new()),
                lightbar_calls: AtomicUsize::new(0),
                dgpu_d0_calls: AtomicUsize::new(0),
                wc_auto_calls: AtomicUsize::new(0),
            }
        }

        fn block_until_released(&self) {
            self.action_entered_count.fetch_add(1, Ordering::SeqCst);
            self.action_entered.notify_waiters();
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap();
            rt.block_on(async {
                if !self.action_released.load(Ordering::SeqCst) {
                    let notified = self.action_gate.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if !self.action_released.load(Ordering::SeqCst) {
                        tokio::time::timeout(Duration::from_secs(3), notified)
                            .await
                            .expect("InterfaceCoverageBackend action_gate must be released before timeout");
                    }
                }
            });
        }
    }

    impl UccdBackend for InterfaceCoverageBackend {
        fn trigger_lightbar_notification(&self, _dnd_active: bool) -> bool {
            self.lightbar_calls.fetch_add(1, Ordering::SeqCst);
            true
        }

        fn set_fan_profile_cpu(&self, _points_json: &str) -> bool {
            true
        }

        fn set_fan_profile_dgpu(&self, _points_json: &str) -> bool {
            true
        }

        fn delete_custom_keyboard_profile(&self, _id: &str) -> bool {
            true
        }

        fn delete_custom_fan_profile(&self, _id: &str) -> bool {
            true
        }

        fn set_dgpu_d0_metrics(&self, _status: bool) -> Result<(), String> {
            self.dgpu_d0_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn set_water_cooler_auto_control(&self, _enabled: bool) -> bool {
            self.wc_auto_calls.fetch_add(1, Ordering::SeqCst);
            true
        }

        fn register_power_request_with_sender(
            &self,
            _sender: &str,
            _name: &str,
            _reason: &str,
            _mode_val: &str,
        ) -> bool {
            if self.block_action.load(Ordering::SeqCst) {
                self.block_until_released();
            }
            true
        }

        fn revoke_disconnected_client_fast(&self, client_id: &str) {
            self.revoked_senders
                .lock()
                .unwrap()
                .push(client_id.to_string());
        }

        fn execute_action_json_with_deadline(
            &self,
            request_json: &str,
            caller_id: &str,
            _caller_uid: Option<u32>,
            _granted_privilege: ucc_contracts::PrivilegeLevel,
            _is_named_pipe: bool,
            _deadline: Option<Instant>,
            _remaining_budget: Option<Duration>,
        ) -> String {
            self.executed_actions
                .lock()
                .unwrap()
                .push((caller_id.to_string(), request_json.to_string()));
            if self.panic_on_action.load(Ordering::SeqCst) {
                panic!("simulated worker panic");
            }
            if self.block_action.load(Ordering::SeqCst) {
                self.block_until_released();
            }
            let dto = ExecuteActionResponseDto {
                contract_version: CONTRACT_VERSION,
                correlation_id: 42,
                outcome: ActionOutcome::Applied {
                    generation: 2,
                    data: json!({"ok": true}),
                },
            };
            serde_json::to_string(&dto).unwrap()
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn interface_direct_dbus_methods_and_legacy_constructors() {
        // Cover UccdLegacyInterface::default() and with_clock() (lines 816-819, 957).
        let _legacy_default = UccdLegacyInterface::default();
        let clock = Arc::new(StepClock::new());
        let _legacy_clocked = UccdLegacyInterface::with_authorizer(
            DefaultUccdBackend::new(),
            Arc::new(AllowAllAuthorizer),
        )
        .with_clock(clock);

        let daemon = PrivateDbusDaemon::spawn().await;
        let backend = Arc::new(InterfaceCoverageBackend::new());
        let tracker = Arc::new(TrackingAuthorizer::new(true));
        let bus_name = unique_bus_name("direct");
        let server = Builder::address(daemon.address.as_str())
            .unwrap()
            .name(bus_name.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        register_uccd_service(&server, backend.clone(), tracker.clone())
            .await
            .unwrap();

        let client = Builder::address(daemon.address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        let proxy = UccdProxy::builder(&client)
            .destination(bus_name.clone())
            .unwrap()
            .path(DBUS_PATH)
            .unwrap()
            .build()
            .await
            .unwrap();

        assert!(proxy.trigger_lightbar_notification(true).await.unwrap());
        assert!(proxy
            .set_fan_profile_cpu(r#"[{"temp":40,"speed":30}]"#)
            .await
            .unwrap());
        assert!(proxy
            .set_fan_profile_dgpu(r#"[{"temp":40,"speed":30}]"#)
            .await
            .unwrap());
        assert!(proxy.delete_custom_keyboard_profile("kb1").await.unwrap());
        assert!(proxy.delete_custom_fan_profile("fan1").await.unwrap());
        proxy.set_dgpu_d0_metrics(true).await.unwrap();
        assert!(proxy.set_water_cooler_auto_control(true).await.unwrap());

        assert_eq!(backend.lightbar_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.dgpu_d0_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.wc_auto_calls.load(Ordering::SeqCst), 1);

        // Verify TriggerLightbarNotification denied path (interface.rs 1772).
        let denied_bus = unique_bus_name("denied");
        let denied_server = Builder::address(daemon.address.as_str())
            .unwrap()
            .name(denied_bus.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        register_uccd_service(
            &denied_server,
            Arc::new(DefaultUccdBackend::new()),
            Arc::new(DenyAllAuthorizer),
        )
        .await
        .unwrap();
        let denied_proxy = UccdProxy::builder(&client)
            .destination(denied_bus)
            .unwrap()
            .path(DBUS_PATH)
            .unwrap()
            .build()
            .await
            .unwrap();
        assert!(!denied_proxy
            .trigger_lightbar_notification(false)
            .await
            .unwrap());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn interface_execute_action_all_lanes_validation_escalation_and_panic() {
        let daemon = PrivateDbusDaemon::spawn().await;
        let backend = Arc::new(InterfaceCoverageBackend::new());
        let bus_name = unique_bus_name("lanes");
        let server = Builder::address(daemon.address.as_str())
            .unwrap()
            .name(bus_name.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        register_uccd_service(&server, backend.clone(), Arc::new(AllowAllAuthorizer))
            .await
            .unwrap();

        let client = Builder::address(daemon.address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        let proxy = UccdProxy::builder(&client)
            .destination(bus_name)
            .unwrap()
            .path(DBUS_PATH)
            .unwrap()
            .build()
            .await
            .unwrap();

        // 1) Oversized requestJson (> 256 KiB) -> ValidationError (4033-4036).
        let oversized = format!(r#"{{"pad":"{}"}}"#, "x".repeat(300 * 1024));
        let ov_dto: ExecuteActionResponseDto =
            serde_json::from_str(&proxy.execute_action_json(&oversized).await.unwrap()).unwrap();
        assert!(matches!(
            ov_dto.outcome,
            ActionOutcome::Rejected(err) if err.code == ActionErrorCode::ValidationError
        ));

        // 2) Malformed JSON with >256-byte error message -> truncated (4043-4047).
        let long_malformed = format!(r#"{{"unknown_{}":"v"}}"#, "é".repeat(200));
        let mal_dto: ExecuteActionResponseDto =
            serde_json::from_str(&proxy.execute_action_json(&long_malformed).await.unwrap())
                .unwrap();
        match mal_dto.outcome {
            ActionOutcome::Rejected(err) => assert!(err.message.len() <= 256),
            other => panic!("expected Rejected, got {other:?}"),
        }

        // 3) ManagePluginReserved -> UnsupportedInVersion (4069-4072).
        let plugin_req = make_action_request_json(
            CoreCommand::ManagePluginReserved {
                plugin_id: "p".to_string(),
            },
            None,
        );
        let plug_dto: ExecuteActionResponseDto =
            serde_json::from_str(&proxy.execute_action_json(&plugin_req).await.unwrap()).unwrap();
        assert!(matches!(
            plug_dto.outcome,
            ActionOutcome::Rejected(err) if err.code == ActionErrorCode::UnsupportedInVersion
        ));

        // 4) Cover all remaining offload lanes + ManageHardware + Profile escalation + SessionBound alive:
        let lane_commands = vec![
            // Charging lane (95) + ManageHardware (4064-4067)
            CoreCommand::SetChargeThresholds {
                start_percent: 40,
                end_percent: 80,
            },
            // Lighting lane (99)
            CoreCommand::SetLightbarSettings {
                settings_json: "{}".to_string(),
            },
            // PowerGpu lane (109)
            CoreCommand::RevertFanProfiles,
            // Cooler lane (115)
            CoreCommand::EnableWaterCooler { enabled: true },
            // Display lane (118)
            CoreCommand::SetDisplayBrightness { percent: 60 },
            // Misc lane (126) + SessionBound lease liveness check (4152-4169)
            CoreCommand::AcquireLease {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::SessionBound,
                ttl_ms: Some(5_000),
                payload: json!({}),
            },
            // Profile escalation: ApplyProfile privileged (47-53)
            CoreCommand::ApplyProfile {
                profile_json: r#"{"odmPowerLimits":{"tdpValues":[45,55,65]}}"#.to_string(),
            },
            // Profile escalation: AddCustomProfile privileged & malformed (47-52)
            CoreCommand::AddCustomProfile {
                profile_json: r#"{"odmPowerLimits":{"tdpValues":[45,55,65]}}"#.to_string(),
            },
            // Profile non-privileged: UpdateCustomProfile benign (47-53)
            CoreCommand::UpdateCustomProfile {
                profile_json: r#"{"id":"quiet","name":"Quiet","fan":{"useControl":true}}"#
                    .to_string(),
            },
        ];
        for cmd in lane_commands {
            let req = make_action_request_json(cmd, Some(5_000));
            let resp_str = proxy.execute_action_json(&req).await.unwrap();
            let dto: ExecuteActionResponseDto = serde_json::from_str(&resp_str).unwrap();
            assert!(
                matches!(dto.outcome, ActionOutcome::Applied { .. }),
                "expected Applied, got {dto:?}"
            );
        }

        // 5) Worker panic inside offload_try -> HardwareUnavailable (575-582, 4247-4251).
        backend.panic_on_action.store(true, Ordering::SeqCst);
        let panic_req =
            make_action_request_json(CoreCommand::SetDisplayBrightness { percent: 50 }, None);
        let panic_dto: ExecuteActionResponseDto =
            serde_json::from_str(&proxy.execute_action_json(&panic_req).await.unwrap()).unwrap();
        assert!(matches!(
            panic_dto.outcome,
            ActionOutcome::Rejected(err) if err.code == ActionErrorCode::HardwareUnavailable
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn interface_execute_action_deadline_expiration_and_auth_denial_paths() {
        let daemon = PrivateDbusDaemon::spawn().await;
        let client_conn = Builder::address(daemon.address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();

        // Case A: Clock advances past deadline during Read auth -> expires before Control auth (4077-4086).
        let clock_a = Arc::new(StepClock::new());
        let auth_a = Arc::new(ClockAdvancingAuthorizer {
            clock: Arc::clone(&clock_a),
            advance_on_action: Some((AuthAction::Read, 200)),
            sleep_on_non_read: None,
            allow_non_read: true,
        });
        let bus_a = unique_bus_name("dl_a");
        let srv_a = Builder::address(daemon.address.as_str())
            .unwrap()
            .name(bus_a.as_str())
            .unwrap()
            .serve_at(
                DBUS_PATH,
                UccdInterface::new_with_backend_authorizer(
                    Arc::new(InterfaceCoverageBackend::new()),
                    auth_a,
                )
                .with_clock(clock_a),
            )
            .unwrap()
            .build()
            .await
            .unwrap();
        let proxy_a = UccdProxy::builder(&client_conn)
            .destination(bus_a)
            .unwrap()
            .path(DBUS_PATH)
            .unwrap()
            .build()
            .await
            .unwrap();
        let req_50ms =
            make_action_request_json(CoreCommand::SetDisplayBrightness { percent: 50 }, Some(50));
        let dto_a: ExecuteActionResponseDto =
            serde_json::from_str(&proxy_a.execute_action_json(&req_50ms).await.unwrap()).unwrap();
        assert!(matches!(
            dto_a.outcome,
            ActionOutcome::CancelledBeforeExecution
        ));
        drop(srv_a);

        // Case B: Control auth sleeps past deadline -> tokio::time::timeout expires (4088-4103).
        let clock_b = Arc::new(StepClock::new());
        let auth_b = Arc::new(ClockAdvancingAuthorizer {
            clock: Arc::clone(&clock_b),
            advance_on_action: None,
            sleep_on_non_read: Some(Duration::from_millis(120)),
            allow_non_read: true,
        });
        let bus_b = unique_bus_name("dl_b");
        let srv_b = Builder::address(daemon.address.as_str())
            .unwrap()
            .name(bus_b.as_str())
            .unwrap()
            .serve_at(
                DBUS_PATH,
                UccdInterface::new_with_backend_authorizer(
                    Arc::new(InterfaceCoverageBackend::new()),
                    auth_b,
                )
                .with_clock(clock_b),
            )
            .unwrap()
            .build()
            .await
            .unwrap();
        let proxy_b = UccdProxy::builder(&client_conn)
            .destination(bus_b)
            .unwrap()
            .path(DBUS_PATH)
            .unwrap()
            .build()
            .await
            .unwrap();
        let dto_b: ExecuteActionResponseDto =
            serde_json::from_str(&proxy_b.execute_action_json(&req_50ms).await.unwrap()).unwrap();
        assert!(matches!(
            dto_b.outcome,
            ActionOutcome::CancelledBeforeExecution
        ));
        drop(srv_b);

        // Case C: Control auth denies -> AuthDenied (4109-4112).
        let clock_c = Arc::new(StepClock::new());
        let auth_c = Arc::new(ClockAdvancingAuthorizer {
            clock: Arc::clone(&clock_c),
            advance_on_action: None,
            sleep_on_non_read: None,
            allow_non_read: false,
        });
        let bus_c = unique_bus_name("dl_c");
        let srv_c = Builder::address(daemon.address.as_str())
            .unwrap()
            .name(bus_c.as_str())
            .unwrap()
            .serve_at(
                DBUS_PATH,
                UccdInterface::new_with_backend_authorizer(
                    Arc::new(InterfaceCoverageBackend::new()),
                    auth_c,
                )
                .with_clock(clock_c),
            )
            .unwrap()
            .build()
            .await
            .unwrap();
        let proxy_c = UccdProxy::builder(&client_conn)
            .destination(bus_c)
            .unwrap()
            .path(DBUS_PATH)
            .unwrap()
            .build()
            .await
            .unwrap();
        let dto_c: ExecuteActionResponseDto =
            serde_json::from_str(&proxy_c.execute_action_json(&req_50ms).await.unwrap()).unwrap();
        assert!(matches!(
            dto_c.outcome,
            ActionOutcome::Rejected(err) if err.code == ActionErrorCode::AuthDenied
        ));
        drop(srv_c);

        // Case D: Clock advances past deadline during Control auth -> expires right after auth (4115-4121).
        let clock_d = Arc::new(StepClock::new());
        let auth_d = Arc::new(ClockAdvancingAuthorizer {
            clock: Arc::clone(&clock_d),
            advance_on_action: Some((AuthAction::Control, 200)),
            sleep_on_non_read: None,
            allow_non_read: true,
        });
        let bus_d = unique_bus_name("dl_d");
        let srv_d = Builder::address(daemon.address.as_str())
            .unwrap()
            .name(bus_d.as_str())
            .unwrap()
            .serve_at(
                DBUS_PATH,
                UccdInterface::new_with_backend_authorizer(
                    Arc::new(InterfaceCoverageBackend::new()),
                    auth_d,
                )
                .with_clock(clock_d),
            )
            .unwrap()
            .build()
            .await
            .unwrap();
        let proxy_d = UccdProxy::builder(&client_conn)
            .destination(bus_d)
            .unwrap()
            .path(DBUS_PATH)
            .unwrap()
            .build()
            .await
            .unwrap();
        let dto_d: ExecuteActionResponseDto =
            serde_json::from_str(&proxy_d.execute_action_json(&req_50ms).await.unwrap()).unwrap();
        assert!(matches!(
            dto_d.outcome,
            ActionOutcome::CancelledBeforeExecution
        ));
        drop(srv_d);
    }

    async fn wait_name_unowned(conn: &zbus::Connection, unique: &str) {
        let dbus_proxy = zbus::fdo::DBusProxy::new(conn).await.unwrap();
        let bus_name = zbus::names::BusName::try_from(unique).unwrap();
        let dl = Instant::now() + Duration::from_secs(2);
        while dbus_proxy
            .name_has_owner(bus_name.clone())
            .await
            .unwrap_or(true)
            && Instant::now() < dl
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            !dbus_proxy.name_has_owner(bus_name).await.unwrap_or(true),
            "caller {unique} must be unowned on bus after disconnect"
        );
    }

    struct CountingAuthorizer {
        calls: Arc<AtomicUsize>,
        notify: Arc<tokio::sync::Notify>,
    }

    impl CountingAuthorizer {
        fn new() -> Self {
            Self {
                calls: Arc::new(AtomicUsize::new(0)),
                notify: Arc::new(tokio::sync::Notify::new()),
            }
        }

        async fn wait_calls(&self, target: usize) {
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let notified = self.notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if self.calls.load(Ordering::SeqCst) >= target {
                        break;
                    }
                    notified.await;
                }
            })
            .await
            .expect("CountingAuthorizer must reach target call count");
        }
    }

    impl Authorizer for CountingAuthorizer {
        fn check_auth<'a>(
            &'a self,
            _conn: &'a zbus::Connection,
            _sender: Option<&'a str>,
            _action: AuthAction,
        ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.notify.notify_waiters();
            Box::pin(async { true })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn interface_lane_busy_queue_full_and_disconnect_revocation() {
        let daemon = PrivateDbusDaemon::spawn().await;
        let backend = Arc::new(InterfaceCoverageBackend::new());
        backend.block_action.store(true, Ordering::SeqCst);

        let bus_name = unique_bus_name("busy_disc");
        let _server = Builder::address(daemon.address.as_str())
            .unwrap()
            .name(bus_name.as_str())
            .unwrap()
            .serve_at(
                DBUS_PATH,
                UccdInterface::new_with_backend_authorizer(
                    backend.clone(),
                    Arc::new(AllowAllAuthorizer),
                ),
            )
            .unwrap()
            .build()
            .await
            .unwrap();

        let client = Builder::address(daemon.address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        let proxy = UccdProxy::builder(&client)
            .destination(bus_name.clone())
            .unwrap()
            .path(DBUS_PATH)
            .unwrap()
            .build()
            .await
            .unwrap();

        // Saturate all 4 permits of Display lane with blocking ExecuteActionJSON calls.
        let disp_req =
            make_action_request_json(CoreCommand::SetDisplayBrightness { percent: 50 }, None);
        let mut blockers = Vec::new();
        for _ in 0..4 {
            let p = proxy.clone();
            let r = disp_req.clone();
            blockers.push(tokio::spawn(async move { p.execute_action_json(&r).await }));
        }
        // Wait for all 4 Display-lane workers to enter and hold permits.
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let n = backend.action_entered.notified();
                tokio::pin!(n);
                n.as_mut().enable();
                if backend.action_entered_count.load(Ordering::SeqCst) >= 4 {
                    break;
                }
                n.await;
            }
        })
        .await
        .expect("all 4 Display-lane workers should enter before timeout");

        // 1) 5th call with short deadline_ms (40ms) -> times out waiting on Display lane -> CancelledBeforeExecution (212, 4232-4240).
        let short_dl_req =
            make_action_request_json(CoreCommand::SetDisplayBrightness { percent: 50 }, Some(40));
        let dl_dto: ExecuteActionResponseDto =
            serde_json::from_str(&proxy.execute_action_json(&short_dl_req).await.unwrap()).unwrap();
        assert!(matches!(
            dl_dto.outcome,
            ActionOutcome::CancelledBeforeExecution
        ));

        // 2) 5th call without deadline -> waits 500ms default offload_queue_timeout -> QueueFull (4242-4245).
        let qf_dto: ExecuteActionResponseDto =
            serde_json::from_str(&proxy.execute_action_json(&disp_req).await.unwrap()).unwrap();
        assert!(matches!(
            qf_dto.outcome,
            ActionOutcome::Rejected(err) if err.code == ActionErrorCode::QueueFull
        ));

        // Release Display lane blockers.
        backend.action_released.store(true, Ordering::SeqCst);
        backend.action_gate.notify_waiters();
        for h in blockers {
            let _ = h.await;
        }

        // 3) Disconnect revocation on RegisterPowerRequest (1868) and SessionBound ExecuteActionJSON (4255-4265):
        backend.action_released.store(false, Ordering::SeqCst);
        let ephemeral1 = Builder::address(daemon.address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        let eph1_sender = ephemeral1.unique_name().unwrap().as_str().to_string();
        let eph1_proxy = UccdProxy::builder(&ephemeral1)
            .destination(bus_name.clone())
            .unwrap()
            .path(DBUS_PATH)
            .unwrap()
            .build()
            .await
            .unwrap();

        let entered = Arc::clone(&backend.action_entered);
        let entered_fut = entered.notified();
        tokio::pin!(entered_fut);
        entered_fut.as_mut().enable();
        let h_reg = tokio::spawn(async move {
            let _ = eph1_proxy
                .register_power_request("app1", "gaming", "ac")
                .await;
        });
        tokio::time::timeout(Duration::from_secs(2), entered_fut)
            .await
            .expect("RegisterPowerRequest must enter blocking backend");
        // Close ephemeral1 connection and deterministically wait until unowned on bus.
        h_reg.abort();
        let _ = ephemeral1.close().await;
        wait_name_unowned(&_server, &eph1_sender).await;
        backend.action_released.store(true, Ordering::SeqCst);
        backend.action_gate.notify_waiters();

        let dl = Instant::now() + Duration::from_secs(2);
        while !backend
            .revoked_senders
            .lock()
            .unwrap()
            .contains(&eph1_sender)
            && Instant::now() < dl
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            backend
                .revoked_senders
                .lock()
                .unwrap()
                .contains(&eph1_sender),
            "RegisterPowerRequest must revoke disconnected sender {eph1_sender}"
        );

        // Now do the same for ExecuteActionJSON with SessionBound AcquireLease!
        backend.action_released.store(false, Ordering::SeqCst);
        let ephemeral2 = Builder::address(daemon.address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        let eph2_sender = ephemeral2.unique_name().unwrap().as_str().to_string();
        let eph2_proxy = UccdProxy::builder(&ephemeral2)
            .destination(bus_name)
            .unwrap()
            .path(DBUS_PATH)
            .unwrap()
            .build()
            .await
            .unwrap();
        let lease_req = make_action_request_json(
            CoreCommand::AcquireLease {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::SessionBound,
                ttl_ms: Some(5_000),
                payload: json!({}),
            },
            None,
        );
        let entered2 = Arc::clone(&backend.action_entered);
        let entered2_fut = entered2.notified();
        tokio::pin!(entered2_fut);
        entered2_fut.as_mut().enable();
        let h_lease = tokio::spawn(async move {
            let _ = eph2_proxy.execute_action_json(&lease_req).await;
        });
        tokio::time::timeout(Duration::from_secs(2), entered2_fut)
            .await
            .expect("SessionBound ExecuteActionJSON must enter blocking backend");
        h_lease.abort();
        let _ = ephemeral2.close().await;
        wait_name_unowned(&_server, &eph2_sender).await;
        backend.action_released.store(true, Ordering::SeqCst);
        backend.action_gate.notify_waiters();

        let dl2 = Instant::now() + Duration::from_secs(2);
        while !backend
            .revoked_senders
            .lock()
            .unwrap()
            .contains(&eph2_sender)
            && Instant::now() < dl2
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            backend
                .revoked_senders
                .lock()
                .unwrap()
                .contains(&eph2_sender),
            "SessionBound ExecuteActionJSON must revoke disconnected sender {eph2_sender}"
        );
    }

    struct CountdownClock {
        base: Instant,
        calls: AtomicUsize,
        expire_after: usize,
        jump_ms: u64,
    }

    impl CountdownClock {
        fn new(expire_after: usize, jump_ms: u64) -> Self {
            Self {
                base: Instant::now(),
                calls: AtomicUsize::new(0),
                expire_after,
                jump_ms,
            }
        }
    }

    impl MonotonicClock for CountdownClock {
        fn now(&self) -> Instant {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n >= self.expire_after {
                self.base + Duration::from_millis(self.jump_ms)
            } else {
                self.base
            }
        }
    }

    struct SlowCancelPolkitAuthority {
        check_entered: Arc<tokio::sync::Notify>,
        cancel_entered: Arc<tokio::sync::Notify>,
        check_calls: Arc<AtomicUsize>,
        cancel_calls: Arc<AtomicUsize>,
        received_cancel_ids: Arc<Mutex<Vec<String>>>,
        cancelled_ids: Arc<Mutex<Vec<String>>>,
        allow_immediately: Arc<AtomicBool>,
    }

    #[zbus::interface(name = "org.freedesktop.PolicyKit1.Authority")]
    impl SlowCancelPolkitAuthority {
        async fn check_authorization(
            &self,
            _subject: (String, HashMap<String, OwnedValue>),
            _action_id: String,
            _details: HashMap<String, String>,
            _flags: u32,
            cancellation_id: String,
        ) -> zbus::fdo::Result<(bool, bool, HashMap<String, String>)> {
            self.check_calls.fetch_add(1, Ordering::SeqCst);
            self.received_cancel_ids
                .lock()
                .unwrap()
                .push(cancellation_id);
            self.check_entered.notify_waiters();
            if self.allow_immediately.load(Ordering::SeqCst) {
                return Ok((true, false, HashMap::new()));
            }
            tokio::time::sleep(Duration::from_secs(10)).await;
            Ok((false, false, HashMap::new()))
        }

        async fn cancel_check_authorization(
            &self,
            cancellation_id: String,
        ) -> zbus::fdo::Result<()> {
            self.cancel_calls.fetch_add(1, Ordering::SeqCst);
            self.cancelled_ids.lock().unwrap().push(cancellation_id);
            self.cancel_entered.notify_waiters();
            tokio::time::sleep(Duration::from_secs(3)).await;
            Ok(())
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auth_polkit_cancel_guard_timeout_invalidates_proxy() {
        let daemon = PrivateDbusDaemon::spawn().await;
        let check_entered = Arc::new(tokio::sync::Notify::new());
        let cancel_entered = Arc::new(tokio::sync::Notify::new());
        let check_calls = Arc::new(AtomicUsize::new(0));
        let cancel_calls = Arc::new(AtomicUsize::new(0));
        let received_cancel_ids = Arc::new(Mutex::new(Vec::new()));
        let cancelled_ids = Arc::new(Mutex::new(Vec::new()));
        let allow_immediately = Arc::new(AtomicBool::new(false));

        let _auth_conn = Builder::address(daemon.address.as_str())
            .unwrap()
            .name("org.freedesktop.PolicyKit1")
            .unwrap()
            .serve_at(
                "/org/freedesktop/PolicyKit1/Authority",
                SlowCancelPolkitAuthority {
                    check_entered: Arc::clone(&check_entered),
                    cancel_entered: Arc::clone(&cancel_entered),
                    check_calls: Arc::clone(&check_calls),
                    cancel_calls: Arc::clone(&cancel_calls),
                    received_cancel_ids: Arc::clone(&received_cancel_ids),
                    cancelled_ids: Arc::clone(&cancelled_ids),
                    allow_immediately: Arc::clone(&allow_immediately),
                },
            )
            .unwrap()
            .build()
            .await
            .unwrap();

        let caller_conn = Builder::address(daemon.address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        let unique = caller_conn.unique_name().unwrap().as_str().to_string();

        let c_clone = caller_conn.clone();
        let u_clone = unique.clone();
        let check_fut = check_entered.notified();
        tokio::pin!(check_fut);
        check_fut.as_mut().enable();
        let cancel_fut = cancel_entered.notified();
        tokio::pin!(cancel_fut);
        cancel_fut.as_mut().enable();
        let handle = tokio::spawn(async move {
            let auth = PolkitAuthorizer::new();
            auth.check_auth(&c_clone, Some(&u_clone), AuthAction::Read)
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), check_fut)
            .await
            .expect("Polkit CheckAuthorization must be invoked before aborting");
        assert_eq!(
            check_calls.load(Ordering::SeqCst),
            1,
            "expected exactly one CheckAuthorization call before abort"
        );
        handle.abort();
        let _ = handle.await;

        // Wait for cancel_check_authorization to be invoked and hit its 2s timeout (auth.rs 899-901).
        tokio::time::timeout(Duration::from_secs(2), cancel_fut)
            .await
            .expect("PolkitCancelGuard drop must invoke CancelCheckAuthorization");
        assert_eq!(
            cancel_calls.load(Ordering::SeqCst),
            1,
            "expected exactly one CancelCheckAuthorization call on drop"
        );
        {
            let received = received_cancel_ids.lock().unwrap();
            let cancelled = cancelled_ids.lock().unwrap();
            assert_eq!(received.len(), 1);
            assert!(
                !received[0].is_empty(),
                "CheckAuthorization must pass a non-empty cancellation_id"
            );
            assert_eq!(
                *cancelled, *received,
                "CancelCheckAuthorization must receive the matching cancellation_id"
            );
        }

        // Allow the 2s cancel timeout to elapse and invalidate the cached Polkit proxy,
        // then verify a subsequent check rebuilds the proxy and succeeds.
        tokio::time::sleep(Duration::from_millis(2_500)).await;
        allow_immediately.store(true, Ordering::SeqCst);
        let auth = PolkitAuthorizer::new();
        let recovered = tokio::time::timeout(
            Duration::from_secs(2),
            auth.check_auth(&caller_conn, Some(&unique), AuthAction::Read),
        )
        .await
        .expect("subsequent Polkit check after proxy invalidation must not hang");
        assert!(
            recovered,
            "PolkitAuthorizer must recover and allow after cancel-timeout proxy invalidation"
        );
        assert_eq!(
            check_calls.load(Ordering::SeqCst),
            2,
            "second CheckAuthorization call must succeed over the rebuilt Polkit proxy"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn interface_countdown_clock_sweeps_every_deadline_checkpoint() {
        let daemon = PrivateDbusDaemon::spawn().await;
        let lease_req = make_action_request_json(
            CoreCommand::AcquireLease {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::SessionBound,
                ttl_ms: Some(5_000),
                payload: json!({}),
            },
            Some(100),
        );

        let mut cancelled_count = 0usize;
        let mut applied_count = 0usize;

        // Sweep `expire_after` across 1..=10 using a fresh client connection each iteration so
        // `resolve_caller_unix_uid` is uncached and every deadline check in auth.rs & interface.rs
        // is deterministically exercised.
        for expire_after in 1..=16 {
            let client_conn = Builder::address(daemon.address.as_str())
                .unwrap()
                .build()
                .await
                .unwrap();
            let clock = Arc::new(CountdownClock::new(expire_after, 500));
            let bus_name = unique_bus_name(&format!("cd{expire_after}"));
            let _srv = Builder::address(daemon.address.as_str())
                .unwrap()
                .name(bus_name.as_str())
                .unwrap()
                .serve_at(
                    DBUS_PATH,
                    UccdInterface::new_with_backend_authorizer(
                        Arc::new(InterfaceCoverageBackend::new()),
                        Arc::new(AllowAllAuthorizer),
                    )
                    .with_clock(clock),
                )
                .unwrap()
                .build()
                .await
                .unwrap();

            let proxy = UccdProxy::builder(&client_conn)
                .destination(bus_name)
                .unwrap()
                .path(DBUS_PATH)
                .unwrap()
                .build()
                .await
                .unwrap();
            let resp = proxy.execute_action_json(&lease_req).await.unwrap();
            let dto: ExecuteActionResponseDto = serde_json::from_str(&resp).unwrap();
            match dto.outcome {
                ActionOutcome::CancelledBeforeExecution => cancelled_count += 1,
                ActionOutcome::Rejected(ref err)
                    if err.code == ActionErrorCode::DeadlineExceeded && !err.retryable =>
                {
                    cancelled_count += 1;
                }
                ActionOutcome::Applied { .. } => applied_count += 1,
                other => panic!("unexpected outcome at expire_after={expire_after}: {other:?}"),
            }
        }
        assert!(
            cancelled_count >= 5,
            "expected multiple deadline checkpoints to trigger CancelledBeforeExecution, got {cancelled_count}"
        );
        assert!(
            applied_count >= 1,
            "expected final iteration to succeed with Applied, got {applied_count}"
        );
    }

    struct GatedAuthorizer {
        entered: Arc<tokio::sync::Notify>,
        gate: Arc<tokio::sync::Notify>,
        released: Arc<AtomicBool>,
    }

    impl Authorizer for GatedAuthorizer {
        fn check_auth<'a>(
            &'a self,
            _conn: &'a zbus::Connection,
            _sender: Option<&'a str>,
            action: AuthAction,
        ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
            let entered = Arc::clone(&self.entered);
            let gate = Arc::clone(&self.gate);
            let released = Arc::clone(&self.released);
            Box::pin(async move {
                if action != AuthAction::Read {
                    entered.notify_waiters();
                    if !released.load(Ordering::SeqCst) {
                        let notified = gate.notified();
                        tokio::pin!(notified);
                        notified.as_mut().enable();
                        if !released.load(Ordering::SeqCst) {
                            tokio::time::timeout(Duration::from_secs(2), notified)
                                .await
                                .expect("GatedAuthorizer gate must be released before timeout");
                        }
                    }
                }
                true
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn interface_queued_disconnect_and_pre_lease_disconnect_checks() {
        let daemon = PrivateDbusDaemon::spawn().await;

        // Part 1: Caller disconnects during Control auth before SessionBound liveness check (interface.rs 4171-4174).
        let auth_entered = Arc::new(tokio::sync::Notify::new());
        let auth_gate = Arc::new(tokio::sync::Notify::new());
        let auth_released = Arc::new(AtomicBool::new(false));
        let backend_pre = Arc::new(InterfaceCoverageBackend::new());
        let bus_pre = unique_bus_name("pre_disc");
        let _srv_pre = Builder::address(daemon.address.as_str())
            .unwrap()
            .name(bus_pre.as_str())
            .unwrap()
            .serve_at(
                DBUS_PATH,
                UccdInterface::new_with_backend_authorizer(
                    Arc::clone(&backend_pre),
                    Arc::new(GatedAuthorizer {
                        entered: Arc::clone(&auth_entered),
                        gate: Arc::clone(&auth_gate),
                        released: Arc::clone(&auth_released),
                    }),
                ),
            )
            .unwrap()
            .build()
            .await
            .unwrap();

        let eph_pre = Builder::address(daemon.address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        let eph_pre_sender = eph_pre.unique_name().unwrap().as_str().to_string();
        let proxy_pre = UccdProxy::builder(&eph_pre)
            .destination(bus_pre.clone())
            .unwrap()
            .path(DBUS_PATH)
            .unwrap()
            .build()
            .await
            .unwrap();
        let lease_req = make_action_request_json(
            CoreCommand::AcquireLease {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::SessionBound,
                ttl_ms: Some(5_000),
                payload: json!({}),
            },
            None,
        );
        let auth_entered_fut = auth_entered.notified();
        tokio::pin!(auth_entered_fut);
        auth_entered_fut.as_mut().enable();
        let h_pre = tokio::spawn(async move {
            let _ = proxy_pre.execute_action_json(&lease_req).await;
        });
        tokio::time::timeout(Duration::from_secs(2), auth_entered_fut)
            .await
            .expect("GatedAuthorizer must enter Control auth for eph_pre");
        h_pre.abort();
        let _ = eph_pre.close().await;
        wait_name_unowned(&_srv_pre, &eph_pre_sender).await;
        auth_released.store(true, Ordering::SeqCst);
        auth_gate.notify_waiters();
        // Barrier RPC on the same service to ensure the post-auth disconnect check has completed.
        let barrier_conn = Builder::address(daemon.address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap();
        let barrier_proxy = UccdProxy::builder(&barrier_conn)
            .destination(bus_pre)
            .unwrap()
            .path(DBUS_PATH)
            .unwrap()
            .build()
            .await
            .unwrap();
        // True Profile-lane FIFO barrier (1 permit) + brief drain ensures the post-auth
        // disconnect check for `eph_pre` has completed before asserting on `executed_actions`.
        let barrier_req = make_action_request_json(
            CoreCommand::AcquireLease {
                resource: LeaseResource::TempProfile,
                scope: LeaseScope::SessionBound,
                ttl_ms: Some(1_000),
                payload: json!({}),
            },
            None,
        );
        let barrier_sender = barrier_conn.unique_name().unwrap().as_str().to_string();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = barrier_proxy
            .execute_action_json(&barrier_req)
            .await
            .expect("Profile-lane barrier RPC must succeed");
        {
            let executed_pre = backend_pre.executed_actions.lock().unwrap();
            assert_eq!(
                executed_pre.len(),
                1,
                "only the active barrier caller ({barrier_sender}) should reach backend, got {executed_pre:?}"
            );
            assert!(
                !executed_pre.iter().any(|(c, _)| c == &eph_pre_sender),
                "TempProfile SessionBound lease for disconnected caller {eph_pre_sender} must NOT reach backend, got {executed_pre:?}"
            );
        }

        // Part 2: Caller queues > 25ms behind saturated Display lane, disconnects, and lane releases ->
        // hits acquire_lane_permit liveness check with deadline (230-255) and without deadline (266-268).
        struct QueuedWaitClock {
            base: Instant,
            offset_ms: std::sync::atomic::AtomicU64,
            calls: AtomicUsize,
            notify: tokio::sync::Notify,
        }
        impl QueuedWaitClock {
            fn new() -> Self {
                Self {
                    base: Instant::now(),
                    offset_ms: std::sync::atomic::AtomicU64::new(0),
                    calls: AtomicUsize::new(0),
                    notify: tokio::sync::Notify::new(),
                }
            }
            async fn wait_calls(&self, target: usize) {
                tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        let notified = self.notify.notified();
                        tokio::pin!(notified);
                        notified.as_mut().enable();
                        if self.calls.load(Ordering::SeqCst) >= target {
                            break;
                        }
                        notified.await;
                    }
                })
                .await
                .expect("timed out waiting for QueuedWaitClock::now");
            }
        }
        impl MonotonicClock for QueuedWaitClock {
            fn now(&self) -> Instant {
                let off = self.offset_ms.load(Ordering::SeqCst);
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.notify.notify_waiters();
                self.base + Duration::from_millis(off)
            }
        }

        for with_deadline in [Some(2_000u64), None] {
            let backend = Arc::new(InterfaceCoverageBackend::new());
            backend.block_action.store(true, Ordering::SeqCst);
            let auth_q = Arc::new(CountingAuthorizer::new());
            let clock_q = Arc::new(QueuedWaitClock::new());
            let bus_q = unique_bus_name(if with_deadline.is_some() { "qd" } else { "qn" });
            let _srv_q = Builder::address(daemon.address.as_str())
                .unwrap()
                .name(bus_q.as_str())
                .unwrap()
                .serve_at(
                    DBUS_PATH,
                    UccdInterface::new_with_backend_authorizer(
                        backend.clone(),
                        Arc::clone(&auth_q) as Arc<dyn Authorizer>,
                    )
                    .with_clock(Arc::clone(&clock_q) as Arc<dyn MonotonicClock>),
                )
                .unwrap()
                .build()
                .await
                .unwrap();

            let holder = Builder::address(daemon.address.as_str())
                .unwrap()
                .build()
                .await
                .unwrap();
            let holder_proxy = UccdProxy::builder(&holder)
                .destination(bus_q.clone())
                .unwrap()
                .path(DBUS_PATH)
                .unwrap()
                .build()
                .await
                .unwrap();

            let disp_req =
                make_action_request_json(CoreCommand::SetDisplayBrightness { percent: 50 }, None);
            let mut blockers = Vec::new();
            for _ in 0..4 {
                let p = holder_proxy.clone();
                let r = disp_req.clone();
                blockers.push(tokio::spawn(async move { p.execute_action_json(&r).await }));
            }
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let notified = backend.action_entered.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if backend.action_entered_count.load(Ordering::SeqCst) >= 4 {
                        break;
                    }
                    notified.await;
                }
            })
            .await
            .expect("all 4 Display lane blockers must enter backend");

            // Ephemeral caller queues on the saturated Display lane, waits > 35ms, then disconnects.
            let eph_q = Builder::address(daemon.address.as_str())
                .unwrap()
                .build()
                .await
                .unwrap();
            let eph_q_sender = eph_q.unique_name().unwrap().as_str().to_string();
            let eph_proxy = UccdProxy::builder(&eph_q)
                .destination(bus_q)
                .unwrap()
                .path(DBUS_PATH)
                .unwrap()
                .build()
                .await
                .unwrap();
            let q_req = make_action_request_json(
                CoreCommand::SetDisplayBrightness { percent: 60 },
                with_deadline,
            );
            let target_auth_calls = auth_q.calls.load(Ordering::SeqCst) + 2;
            let base_clock_calls = clock_q.calls.load(Ordering::SeqCst);
            let h_q = tokio::spawn(async move {
                let _ = eph_proxy.execute_action_json(&q_req).await;
            });
            auth_q.wait_calls(target_auth_calls).await;
            // Wait deterministically for h_q to sample wait_start after try_acquire_owned fails,
            // then advance the injected clock by 60ms (> 25ms liveness threshold).
            let expected_clock_calls =
                base_clock_calls + if with_deadline.is_some() { 12 } else { 5 };
            clock_q.wait_calls(expected_clock_calls).await;
            clock_q.offset_ms.store(60, Ordering::SeqCst);
            h_q.abort();
            let _ = eph_q.close().await;
            wait_name_unowned(&_srv_q, &eph_q_sender).await;

            // Release blockers so the queued call wakes up and runs sender_is_alive_with_timeout!
            backend.action_released.store(true, Ordering::SeqCst);
            backend.action_gate.notify_waiters();
            for h in blockers {
                let res = h
                    .await
                    .expect("blocker task must not panic")
                    .expect("active holder Display-lane RPC must succeed");
                assert!(!res.is_empty());
            }
            // Full 4-permit Display-lane saturation barrier: holding all 4 permits simultaneously
            // proves any earlier queued waiter on the semaphore has completely drained.
            backend.action_entered_count.store(0, Ordering::SeqCst);
            backend.action_released.store(false, Ordering::SeqCst);
            backend.block_action.store(true, Ordering::SeqCst);
            let mut barriers = Vec::with_capacity(4);
            for _ in 0..4 {
                let p = holder_proxy.clone();
                let r = disp_req.clone();
                barriers.push(tokio::spawn(async move { p.execute_action_json(&r).await }));
            }
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let notified = backend.action_entered.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if backend.action_entered_count.load(Ordering::SeqCst) >= 4 {
                        break;
                    }
                    notified.await;
                }
            })
            .await
            .expect("all 4 Display-lane barrier RPCs must acquire permits");
            backend.action_released.store(true, Ordering::SeqCst);
            backend.action_gate.notify_waiters();
            for h in barriers {
                let res = h
                    .await
                    .expect("barrier task must not panic")
                    .expect("Display-lane barrier RPC must succeed");
                assert!(!res.is_empty());
            }
            {
                let executed = backend.executed_actions.lock().unwrap();
                assert_eq!(
                    executed.len(),
                    8,
                    "only the 4 active holder requests + 4 barrier RPCs should reach backend (with_deadline={with_deadline:?}), got {executed:?}"
                );
                assert!(
                    !executed.iter().any(|(caller, req)| {
                        caller == &eph_q_sender || req.contains(r#""percent":60"#)
                    }),
                    "SetDisplayBrightness(60) from disconnected caller {eph_q_sender} must NOT reach backend (with_deadline={with_deadline:?})"
                );
            }
        }
    }
}
