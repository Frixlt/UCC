// SPDX-License-Identifier: GPL-3.0-or-later

//! Windows Named Pipes IPC transport with SDDL ACL/SID enforcement (`M15.1`, `ADR-06`).
//!
//! Provides:
//! - [`WINDOWS_PIPE_SDDL`] and [`PipeAclPolicy`] parser/validator enforcing local-only SID
//!   restrictions (`SY`, `BA`, `IU`; denying `WD`/`Everyone`, `AN`/`Anonymous`, `NU`/`Network`).
//! - Portable [`NamedPipeTransport`], [`NamedPipeConnection`], [`MockNamedPipeTransport`], and
//!   [`NamedPipeServer`] serving framed JSON-RPC requests via [`dispatch_json_rpc_with_identity_and_clock`]
//!   with [`MAX_IPC_FRAME_BYTES`] enforcement and clean `AtomicBool` shutdown.
//! - Real `#[cfg(windows)]` `Win32NamedPipeTransport` and `Win32NamedPipeClient` bound directly
//!   to `kernel32` and `advapi32` with zero additional Cargo dependencies.

use crate::backend::UccdBackend;
use crate::clock::{default_clock, MonotonicClock};
use crate::ipc::{
    decode_frame_bounded, dispatch_json_rpc_with_identity_and_clock, encode_frame, CallerIdentity,
    IpcRequest, IpcResponse, WindowsTransportAuthority, MAX_IPC_FRAME_BYTES,
    MAX_IPC_RESPONSE_BYTES, WINDOWS_NAMED_PIPE_PATH,
};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use thiserror::Error;

/// Default SDDL DACL for `\\.\pipe\ucc-rusted`:
/// - `D:P` — Protected DACL (no inherited ACEs)
/// - `(A;;GA;;;SY)` — LocalSystem: Generic All
/// - `(A;;GA;;;BA)` — Local Administrators: Generic All
/// - `(A;;0x0012019b;;;IU)` — Interactive local users: Read/Write data & attributes ONLY
///   (explicitly excludes `FILE_CREATE_PIPE_INSTANCE` which `GW`/`GENERIC_WRITE` would grant).
///
/// Explicitly omits `WD` (Everyone), `AN` (Anonymous), `NU` (Network), `AU` (Authenticated Users),
/// and `BG` (Built-in Guests).
pub const WINDOWS_PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x0012019b;;;IU)";

const REQUIRED_ALLOW_SIDS: &[&str] = &["SY", "BA", "IU"];
const ALLOWED_INTERACTIVE_RIGHTS: &[&str] = &["0X0012019B", "GR"];

fn is_deny_ace_type(ace_type: &str) -> bool {
    matches!(ace_type, "D" | "OD" | "XD" | "ZD")
}

fn is_allow_ace_type(ace_type: &str) -> bool {
    matches!(ace_type, "A" | "OA" | "XA" | "ZA")
}

/// Validation errors returned by [`PipeAclPolicy::parse_and_validate`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PipeAclError {
    #[error("SDDL must start with a protected DACL ('D:P')")]
    MissingProtectedDacl,
    #[error("SDDL contains malformed ACE syntax: {0}")]
    MalformedAce(String),
    #[error("SDDL allows forbidden principal SID '{0}'")]
    ForbiddenAllowSid(String),
    #[error("SDDL interactive user ('IU') ACE grants overly broad rights '{0}'")]
    ExcessiveInteractiveRights(String),
    #[error("SDDL is missing required allow ACE for principal SID '{0}'")]
    MissingRequiredSid(String),
}

/// Single parsed SDDL Access Control Entry `(ace_type;ace_flags;rights;obj;inherit_obj;sid)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipeAce {
    pub ace_type: String,
    pub ace_flags: String,
    pub rights: String,
    pub object_guid: String,
    pub inherit_object_guid: String,
    pub account_sid: String,
}

/// Validated SDDL ACL policy for the UCC Windows Named Pipe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipeAclPolicy {
    sddl: String,
    aces: Vec<PipeAce>,
}

impl PipeAclPolicy {
    /// Parses and validates an SDDL string against UCC pipe security invariants:
    /// - Must start with protected DACL prefix `D:P`
    /// - Must not allow `WD` (Everyone), `AN` (Anonymous), `NU` (Network), `AU`, or `BG`
    /// - Must allow `SY` (LocalSystem), `BA` (Administrators), and `IU` (Interactive Users)
    /// - Must not grant `GA` (Generic All), `WD` (Write DAC), or `WO` (Write Owner) to `IU`
    pub fn parse_and_validate(sddl: &str) -> Result<Self, PipeAclError> {
        let trimmed = sddl.trim();
        let Some(rest) = trimmed.strip_prefix("D:P") else {
            return Err(PipeAclError::MissingProtectedDacl);
        };

        let mut aces = Vec::new();
        let mut remaining = rest;
        while !remaining.is_empty() {
            let Some(after_open) = remaining.strip_prefix('(') else {
                return Err(PipeAclError::MalformedAce(remaining.to_string()));
            };
            let Some(close_idx) = after_open.find(')') else {
                return Err(PipeAclError::MalformedAce(remaining.to_string()));
            };
            let body = &after_open[..close_idx];
            let fields: Vec<&str> = body.split(';').collect();
            if fields.len() != 6 {
                return Err(PipeAclError::MalformedAce(format!("({body})")));
            }
            let ace = PipeAce {
                ace_type: fields[0].trim().to_ascii_uppercase(),
                ace_flags: fields[1].trim().to_string(),
                rights: fields[2].trim().to_ascii_uppercase(),
                object_guid: fields[3].trim().to_string(),
                inherit_object_guid: fields[4].trim().to_string(),
                account_sid: fields[5].trim().to_ascii_uppercase(),
            };
            if ace.ace_type.is_empty() || ace.rights.is_empty() || ace.account_sid.is_empty() {
                return Err(PipeAclError::MalformedAce(format!("({body})")));
            }
            aces.push(ace);
            remaining = &after_open[close_idx + 1..];
        }

        if aces.is_empty() {
            return Err(PipeAclError::MalformedAce("no ACE entries present".into()));
        }

        for ace in &aces {
            if is_deny_ace_type(&ace.ace_type) {
                if REQUIRED_ALLOW_SIDS.contains(&ace.account_sid.as_str()) {
                    return Err(PipeAclError::MalformedAce(format!(
                        "deny ACE not permitted for required SID {}",
                        ace.account_sid
                    )));
                }
            } else if is_allow_ace_type(&ace.ace_type) {
                if !REQUIRED_ALLOW_SIDS.contains(&ace.account_sid.as_str()) {
                    return Err(PipeAclError::ForbiddenAllowSid(ace.account_sid.clone()));
                }
                if ace.account_sid == "IU"
                    && !ALLOWED_INTERACTIVE_RIGHTS.contains(&ace.rights.as_str())
                {
                    return Err(PipeAclError::ExcessiveInteractiveRights(ace.rights.clone()));
                }
            } else {
                return Err(PipeAclError::MalformedAce(format!(
                    "unsupported ACE type '{}'",
                    ace.ace_type
                )));
            }
        }

        for required_sid in REQUIRED_ALLOW_SIDS {
            let has_allow = aces
                .iter()
                .any(|ace| is_allow_ace_type(&ace.ace_type) && ace.account_sid == *required_sid);
            if !has_allow {
                return Err(PipeAclError::MissingRequiredSid(
                    (*required_sid).to_string(),
                ));
            }
        }

        Ok(Self {
            sddl: trimmed.to_string(),
            aces,
        })
    }

    /// Returns the default hardened SDDL policy ([`WINDOWS_PIPE_SDDL`]).
    pub fn default_policy() -> Self {
        Self {
            sddl: WINDOWS_PIPE_SDDL.to_string(),
            aces: vec![
                PipeAce {
                    ace_type: "A".to_string(),
                    ace_flags: String::new(),
                    rights: "GA".to_string(),
                    object_guid: String::new(),
                    inherit_object_guid: String::new(),
                    account_sid: "SY".to_string(),
                },
                PipeAce {
                    ace_type: "A".to_string(),
                    ace_flags: String::new(),
                    rights: "GA".to_string(),
                    object_guid: String::new(),
                    inherit_object_guid: String::new(),
                    account_sid: "BA".to_string(),
                },
                PipeAce {
                    ace_type: "A".to_string(),
                    ace_flags: String::new(),
                    rights: "0X0012019B".to_string(),
                    object_guid: String::new(),
                    inherit_object_guid: String::new(),
                    account_sid: "IU".to_string(),
                },
            ],
        }
    }

    /// Returns the validated SDDL string.
    pub fn sddl(&self) -> &str {
        &self.sddl
    }

    /// Returns the parsed ACE list.
    pub fn aces(&self) -> &[PipeAce] {
        &self.aces
    }

    /// Returns `true` if the policy contains an Allow ACE for `sid` (and no Deny ACE).
    pub fn allows_sid(&self, sid: &str) -> bool {
        let denied = self.aces.iter().any(|ace| {
            is_deny_ace_type(&ace.ace_type) && ace.account_sid.eq_ignore_ascii_case(sid)
        });
        if denied {
            return false;
        }
        self.aces.iter().any(|ace| {
            is_allow_ace_type(&ace.ace_type) && ace.account_sid.eq_ignore_ascii_case(sid)
        })
    }

    /// Returns `true` if `sid` is explicitly denied or absent from Allow ACEs.
    pub fn denies_or_omits_sid(&self, sid: &str) -> bool {
        !self.allows_sid(sid)
    }

    /// Returns `true` when `sid` represents a privileged Windows principal (`SY` or `BA`).
    pub fn is_privileged_sid(sid: &str) -> bool {
        sid.eq_ignore_ascii_case("SY") || sid.eq_ignore_ascii_case("BA")
    }
}

/// Errors returned by Named Pipe transports and server operations.
#[derive(Debug, Error)]
pub enum NamedPipeError {
    #[error("pipe ACL policy error: {0}")]
    InvalidAcl(#[from] PipeAclError),
    #[error("IPC frame exceeds maximum size of {max} bytes (got {actual} bytes)")]
    FrameTooLarge { actual: usize, max: usize },
    #[error("invalid UTF-8 or JSON frame: {0}")]
    InvalidFrame(String),
    #[error("named pipe I/O error: {0}")]
    Io(String),
    #[error("client disconnected")]
    Disconnected,
    #[error("named pipe server shutting down")]
    Shutdown,
}

impl NamedPipeError {
    /// Returns `true` when an error from [`NamedPipeTransport::accept_with_shutdown`] is fatal
    /// and must stop [`NamedPipeServer::run_until_shutdown`] immediately (`R1-02`).
    ///
    /// Configuration/ACL failures (`InvalidAcl`) and explicit shutdown (`Shutdown`) are fatal,
    /// whereas transient per-connection I/O failures (`Io`, `Disconnected`, etc.) are recoverable.
    pub fn is_fatal_accept_error(&self) -> bool {
        matches!(self, Self::InvalidAcl(_) | Self::Shutdown)
    }
}

/// Windows Mandatory Integrity Level RIDs for Named Pipe client authorization (`R10-A2-001`).
pub const SECURITY_MANDATORY_UNTRUSTED_RID: u32 = 0x0000_0000;
pub const SECURITY_MANDATORY_LOW_RID: u32 = 0x0000_1000;
pub const SECURITY_MANDATORY_MEDIUM_RID: u32 = 0x0000_2000;
pub const SECURITY_MANDATORY_HIGH_RID: u32 = 0x0000_3000;
pub const SECURITY_MANDATORY_SYSTEM_RID: u32 = 0x0000_4000;
/// Sentinel returned by `WTSGetActiveConsoleSessionId` when no physical console session is attached.
pub const NO_ACTIVE_CONSOLE_SESSION_ID: u32 = 0xFFFF_FFFF;

/// Validates that a Windows Named Pipe path uses the local `\\.\pipe\<name>` namespace
/// without traversal (`..`), path separators, or embedded NUL bytes (`R1-02`).
pub fn validate_local_pipe_path(pipe_path: &str) -> Result<(), NamedPipeError> {
    let Some(name) = pipe_path.strip_prefix(r"\\.\pipe\") else {
        return Err(NamedPipeError::Io(format!(
            r"invalid Windows Named Pipe path '{}': must use local \\.\pipe\<name> namespace",
            pipe_path
        )));
    };
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains("..")
        || name.contains(['\\', '/', '\0'])
    {
        return Err(NamedPipeError::Io(format!(
            "invalid Windows Named Pipe name in '{}'",
            pipe_path
        )));
    }
    Ok(())
}

/// Parses a single Named Pipe message buffer into one UTF-8 frame bounded by `max_bytes`.
///
/// Enforces message-mode framing without cross-frame read-ahead: any message containing more
/// than one newline-delimited frame is rejected so callers cannot smuggle multiple frames under
/// a single impersonation check (`R10-A2-001`).
pub fn parse_single_message_frame(
    message: &[u8],
    max_bytes: usize,
) -> Result<String, NamedPipeError> {
    if message.is_empty() {
        return Err(NamedPipeError::InvalidFrame(
            "empty IPC message frame".to_string(),
        ));
    }
    let payload = message
        .strip_suffix(b"\r\n")
        .or_else(|| message.strip_suffix(b"\n"))
        .unwrap_or(message);
    if payload.contains(&b'\n') {
        return Err(NamedPipeError::InvalidFrame(
            "multiple frames in a single Named Pipe message are not permitted".to_string(),
        ));
    }
    if payload.len() > max_bytes {
        return Err(NamedPipeError::FrameTooLarge {
            actual: payload.len(),
            max: max_bytes,
        });
    }
    let text =
        std::str::from_utf8(payload).map_err(|e| NamedPipeError::InvalidFrame(e.to_string()))?;
    Ok(text.to_string())
}

/// Evaluates Windows token role, mandatory integrity level (`TokenIntegrityLevel`), and
/// console session binding (`TokenSessionId` vs `WTSGetActiveConsoleSessionId`) (`R10-A2-001`).
///
/// Returns `(role_prefix, is_privileged)` on success:
/// - Rejects any token with integrity level `< SECURITY_MANDATORY_MEDIUM_RID`.
/// - Requires integrity level `>= SECURITY_MANDATORY_HIGH_RID` (including `SYSTEM`) for
///   `is_privileged` (`SY` / `BA`).
/// - For interactive users (`IU`, excluding `SY`/`BA`), requires `TokenSessionId` to match the
///   active physical console session and rejects `0xFFFFFFFF` or foreign sessions.
pub fn validate_windows_client_security_context(
    is_system: bool,
    is_admin: bool,
    is_interactive: bool,
    integrity_rid: u32,
    session_id: u32,
    active_console_session_id: u32,
) -> Result<(&'static str, bool), NamedPipeError> {
    if integrity_rid < SECURITY_MANDATORY_MEDIUM_RID {
        return Err(NamedPipeError::Io(format!(
            "pipe client token integrity level 0x{integrity_rid:04x} is below Medium (0x{SECURITY_MANDATORY_MEDIUM_RID:04x})"
        )));
    }
    if is_system {
        if integrity_rid < SECURITY_MANDATORY_HIGH_RID {
            return Err(NamedPipeError::Io(format!(
                "SY pipe client token integrity level 0x{integrity_rid:04x} is below High (0x{SECURITY_MANDATORY_HIGH_RID:04x})"
            )));
        }
        return Ok(("SY", true));
    }
    if is_admin {
        if integrity_rid >= SECURITY_MANDATORY_HIGH_RID {
            return Ok(("BA", true));
        }
        if !is_interactive {
            return Err(NamedPipeError::Io(format!(
                "BA pipe client token integrity level 0x{integrity_rid:04x} is below High (0x{SECURITY_MANDATORY_HIGH_RID:04x})"
            )));
        }
    }
    if is_interactive {
        if active_console_session_id == NO_ACTIVE_CONSOLE_SESSION_ID {
            return Err(NamedPipeError::Io(
                "no active console session (WTSGetActiveConsoleSessionId returned 0xFFFFFFFF); rejecting IU pipe client".to_string(),
            ));
        }
        if session_id == NO_ACTIVE_CONSOLE_SESSION_ID || session_id != active_console_session_id {
            return Err(NamedPipeError::Io(format!(
                "IU pipe client session {session_id} does not match active console session {active_console_session_id}"
            )));
        }
        return Ok(("IU", false));
    }
    Err(NamedPipeError::Io(
        "pipe client token is not a member of SY, BA, or IU".to_string(),
    ))
}

/// Validates Windows token security context and builds a transport-bound [`CallerIdentity`]
/// populated with [`WindowsTransportAuthority`] (`session_id`, `integrity_rid`, `logon_id`) (`UCC-08`).
#[allow(clippy::too_many_arguments)]
pub fn build_windows_caller_identity(
    principal_builder: impl FnOnce(&'static str) -> String,
    is_system: bool,
    is_admin: bool,
    is_interactive: bool,
    integrity_rid: u32,
    session_id: u32,
    active_console_session_id: u32,
    logon_id: u64,
) -> Result<CallerIdentity, NamedPipeError> {
    let (role, is_privileged) = validate_windows_client_security_context(
        is_system,
        is_admin,
        is_interactive,
        integrity_rid,
        session_id,
        active_console_session_id,
    )?;
    let principal = principal_builder(role);
    let authority = WindowsTransportAuthority {
        session_id,
        integrity_rid,
        logon_id,
    };
    let identity = if is_privileged {
        CallerIdentity::privileged(principal)
    } else {
        CallerIdentity::interactive(principal)
    };
    Ok(identity.with_windows_authority(authority))
}

/// A single connected client session over a Named Pipe transport.
pub trait NamedPipeConnection: Send + 'static {
    /// Returns the verified caller identity for this client connection.
    ///
    /// Strictly fail-closed: implementations must return `Err` if identity verification fails.
    fn caller_identity(&self) -> Result<CallerIdentity, NamedPipeError>;

    /// Reads one newline-delimited UTF-8 frame bounded by `max_bytes`.
    /// Returns `Ok(None)` on clean EOF.
    fn read_frame(&mut self, max_bytes: usize) -> Result<Option<String>, NamedPipeError>;

    /// Writes one newline-delimited UTF-8 response frame.
    fn write_frame(&mut self, frame: &str) -> Result<(), NamedPipeError>;

    /// Returns the caller identity if it is already known before reading the first frame.
    ///
    /// Win32 Named Pipes require reading at least one byte before `ImpersonateNamedPipeClient`
    /// succeeds; `Win32NamedPipeConnection` inspects the client's process token to pre-identify
    /// privileged (`SY`/`BA`) callers for reserved worker slots, while unprivileged or
    /// uninspectable clients return `None` until the first frame is read.
    fn pre_read_caller_identity(&self) -> Option<CallerIdentity> {
        None
    }

    /// Returns a pre-read client identifier (for example `pid:<pid>`) available before reading
    /// the first frame, used to enforce per-client quotas on unidentified connections.
    fn pre_read_client_key(&self) -> Option<String> {
        None
    }

    /// Configures an upper bound on per-I/O wait duration for the next read/write call.
    fn set_io_timeout(&mut self, _timeout: Duration) {}
}

/// Platform-abstracted Named Pipe server transport.
pub trait NamedPipeTransport: Send + Sync {
    type Connection: NamedPipeConnection;

    /// Named pipe path (e.g. `\\.\pipe\ucc-rusted`).
    fn pipe_path(&self) -> &str;

    /// Validated SDDL ACL policy applied to the pipe.
    fn acl_policy(&self) -> &PipeAclPolicy;

    /// Pre-binds the initial listening endpoint before signaling readiness (e.g. `SERVICE_RUNNING`).
    ///
    /// Default implementation is a no-op for in-memory/mock transports.
    fn prepare_listener(&self) -> Result<(), NamedPipeError> {
        Ok(())
    }

    /// Accepts the next client connection, or returns `Ok(None)` when no further connections
    /// are pending (e.g. mock queue drained or shutdown).
    fn accept(&self) -> Result<Option<Self::Connection>, NamedPipeError>;

    /// Accepts the next client connection while cooperatively observing an external `shutdown` flag.
    fn accept_with_shutdown(
        &self,
        shutdown: &AtomicBool,
    ) -> Result<Option<Self::Connection>, NamedPipeError> {
        if shutdown.load(Ordering::SeqCst) {
            return Ok(None);
        }
        self.accept()
    }

    /// Wakes any blocked `accept()` or connection I/O wait when server shutdown begins.
    fn signal_shutdown(&self) {}
}

/// In-memory mock connection for cross-platform testing of Named Pipe IPC.
#[derive(Debug)]
pub struct MockNamedPipeConnection {
    caller: CallerIdentity,
    incoming: VecDeque<String>,
    outgoing: Arc<Mutex<Vec<String>>>,
}

impl MockNamedPipeConnection {
    /// Creates a new mock client connection with pre-queued request frames.
    pub fn new(caller: CallerIdentity, frames: Vec<String>) -> (Self, Arc<Mutex<Vec<String>>>) {
        let outgoing = Arc::new(Mutex::new(Vec::new()));
        let conn = Self {
            caller,
            incoming: VecDeque::from(frames),
            outgoing: Arc::clone(&outgoing),
        };
        (conn, outgoing)
    }
}

impl NamedPipeConnection for MockNamedPipeConnection {
    fn caller_identity(&self) -> Result<CallerIdentity, NamedPipeError> {
        Ok(self.caller.clone())
    }

    fn pre_read_caller_identity(&self) -> Option<CallerIdentity> {
        Some(self.caller.clone())
    }

    fn read_frame(&mut self, max_bytes: usize) -> Result<Option<String>, NamedPipeError> {
        let Some(frame) = self.incoming.pop_front() else {
            return Ok(None);
        };
        parse_single_message_frame(frame.as_bytes(), max_bytes).map(Some)
    }

    fn write_frame(&mut self, frame: &str) -> Result<(), NamedPipeError> {
        let mut out = self.outgoing.lock().unwrap_or_else(|e| e.into_inner());
        out.push(frame.to_string());
        Ok(())
    }
}

/// In-memory mock Named Pipe transport supporting SDDL validation and queued client sessions.
#[derive(Debug)]
pub struct MockNamedPipeTransport {
    pipe_path: String,
    acl_policy: PipeAclPolicy,
    pending_connections: Mutex<VecDeque<MockNamedPipeConnection>>,
}

impl MockNamedPipeTransport {
    /// Creates a new mock transport after validating `sddl` via [`PipeAclPolicy`].
    pub fn new(pipe_path: impl Into<String>, sddl: &str) -> Result<Self, NamedPipeError> {
        let acl_policy = PipeAclPolicy::parse_and_validate(sddl)?;
        Ok(Self {
            pipe_path: pipe_path.into(),
            acl_policy,
            pending_connections: Mutex::new(VecDeque::new()),
        })
    }

    /// Creates a mock transport configured with [`WINDOWS_NAMED_PIPE_PATH`] and
    /// [`WINDOWS_PIPE_SDDL`].
    pub fn default_secure() -> Self {
        Self {
            pipe_path: WINDOWS_NAMED_PIPE_PATH.to_string(),
            acl_policy: PipeAclPolicy::default_policy(),
            pending_connections: Mutex::new(VecDeque::new()),
        }
    }

    /// Enqueues a mock client session and returns a handle to capture response frames written
    /// back to that client.
    pub fn enqueue_session(
        &self,
        caller: CallerIdentity,
        frames: Vec<String>,
    ) -> Arc<Mutex<Vec<String>>> {
        let (conn, outgoing) = MockNamedPipeConnection::new(caller, frames);
        let mut queue = self
            .pending_connections
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        queue.push_back(conn);
        outgoing
    }
}

impl NamedPipeTransport for MockNamedPipeTransport {
    type Connection = MockNamedPipeConnection;

    fn pipe_path(&self) -> &str {
        &self.pipe_path
    }

    fn acl_policy(&self) -> &PipeAclPolicy {
        &self.acl_policy
    }

    fn accept(&self) -> Result<Option<Self::Connection>, NamedPipeError> {
        let mut queue = self
            .pending_connections
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Ok(queue.pop_front())
    }
}

/// Summary counters returned by [`NamedPipeServer::run_until_shutdown`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ServerStats {
    pub connections_served: usize,
    pub requests_served: usize,
    pub rejected_frames: usize,
    pub unjoined_workers: usize,
}

/// Default maximum concurrent Named Pipe client worker threads.
pub const DEFAULT_MAX_PIPE_WORKERS: usize = 16;
/// Default number of worker slots reserved for privileged (`SY`/`BA`) clients.
pub const DEFAULT_PRIVILEGED_RESERVED_WORKERS: usize = 4;
/// Default maximum concurrent active connections per unprivileged (`IU`) client/SID.
pub const DEFAULT_MAX_CONNECTIONS_PER_UNPRIVILEGED_CLIENT: usize = 4;
/// Default timeout waiting for the first frame on a newly accepted connection (in milliseconds),
/// so idle/empty pipes quickly release worker slots.
pub const FIRST_FRAME_IO_TIMEOUT_MS: u32 = 5_000;
/// Default timeout waiting for a bounded worker slot before rejecting a new connection.
pub const DEFAULT_WORKER_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);
/// Upper bound on accept-loop wait time for unidentified or unprivileged connections when
/// quotas are saturated, so silent/flooding clients cannot stall privileged accepts.
const UNPRIVILEGED_OVERFLOW_ACQUIRE_TIMEOUT: Duration = Duration::from_millis(25);
/// Default per-connection idle timeout (refreshed on each valid request frame).
pub const DEFAULT_CONNECTION_TIMEOUT: Duration = Duration::from_secs(300);
/// Default bounded deadline for joining active IPC worker threads after shutdown (`UCC-18`).
pub const DEFAULT_WORKER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

fn default_privileged_reserved(max_workers: usize) -> usize {
    if max_workers <= 1 {
        0
    } else {
        (max_workers / 4).max(1).min(max_workers - 1)
    }
}

fn client_quota_key(principal: &str) -> &str {
    if let Some(idx) = principal.find(":sid:") {
        let after = &principal[idx + 1..];
        return after
            .split(":pid:")
            .next()
            .unwrap_or(after)
            .split(":conn:")
            .next()
            .unwrap_or(after);
    }
    principal.split(":conn:").next().unwrap_or(principal)
}

fn decrement_key_count(map: &mut HashMap<String, usize>, key: &str) {
    if let Some(count) = map.get_mut(key) {
        *count = count.saturating_sub(1);
        if *count == 0 {
            map.remove(key);
        }
    }
}

struct PoolState {
    active_total: usize,
    active_unprivileged: usize,
    active_unidentified: usize,
    unprivileged_by_client: HashMap<String, usize>,
    active_by_pre_read_key: HashMap<String, usize>,
}

struct BoundedWorkerPool {
    max_workers: usize,
    max_unprivileged: usize,
    max_per_unprivileged_client: usize,
    state: Mutex<PoolState>,
    cvar: Condvar,
}

#[derive(Clone, Copy)]
enum AcquireKind<'a> {
    Privileged,
    Unprivileged(&'a str),
    Unidentified(Option<&'a str>),
}

enum PermitKind {
    Unidentified(Option<String>),
    Privileged,
    Unprivileged(String),
}

struct WorkerPermit {
    pool: Arc<BoundedWorkerPool>,
    kind: PermitKind,
}

impl WorkerPermit {
    fn classify(&mut self, caller: &CallerIdentity) -> Result<(), String> {
        let mut state = self.pool.state.lock().unwrap_or_else(|e| e.into_inner());
        match &self.kind {
            PermitKind::Unidentified(_) => {
                if caller.is_privileged {
                    let old = std::mem::replace(&mut self.kind, PermitKind::Privileged);
                    state.active_unidentified = state.active_unidentified.saturating_sub(1);
                    if let PermitKind::Unidentified(Some(pre_key)) = old {
                        decrement_key_count(&mut state.active_by_pre_read_key, &pre_key);
                    }
                    self.pool.cvar.notify_all();
                    return Ok(());
                }
                let key = client_quota_key(&caller.principal);
                if state.active_unprivileged >= self.pool.max_unprivileged {
                    return Err(format!(
                        "unprivileged connection pool quota ({}/{}) exhausted",
                        state.active_unprivileged, self.pool.max_unprivileged
                    ));
                }
                let client_active = state.unprivileged_by_client.get(key).copied().unwrap_or(0);
                if client_active >= self.pool.max_per_unprivileged_client {
                    return Err(format!(
                        "per-client connection quota ({}/{}) exhausted for {key}",
                        client_active, self.pool.max_per_unprivileged_client
                    ));
                }
                let key_owned = key.to_string();
                let old =
                    std::mem::replace(&mut self.kind, PermitKind::Unprivileged(key_owned.clone()));
                state.active_unidentified = state.active_unidentified.saturating_sub(1);
                if let PermitKind::Unidentified(Some(pre_key)) = old {
                    decrement_key_count(&mut state.active_by_pre_read_key, &pre_key);
                }
                state.active_unprivileged += 1;
                *state.unprivileged_by_client.entry(key_owned).or_insert(0) += 1;
                self.pool.cvar.notify_all();
                Ok(())
            }
            PermitKind::Privileged => {
                if caller.is_privileged {
                    return Ok(());
                }
                // Downgrade from a pre-read privileged slot to an authoritative unprivileged
                // identity: enforce both global unprivileged and per-client quotas fail-closed
                // so an unprivileged thread token can never occupy a reserved privileged slot.
                let key = client_quota_key(&caller.principal);
                let unpriv_used = state
                    .active_unprivileged
                    .saturating_add(state.active_unidentified);
                if unpriv_used >= self.pool.max_unprivileged {
                    return Err(format!(
                        "unprivileged connection pool quota ({unpriv_used}/{}) exhausted on privilege downgrade",
                        self.pool.max_unprivileged
                    ));
                }
                let client_active = state.unprivileged_by_client.get(key).copied().unwrap_or(0);
                if client_active >= self.pool.max_per_unprivileged_client {
                    return Err(format!(
                        "per-client connection quota ({}/{}) exhausted for {key}",
                        client_active, self.pool.max_per_unprivileged_client
                    ));
                }
                let key_owned = key.to_string();
                self.kind = PermitKind::Unprivileged(key_owned.clone());
                state.active_unprivileged += 1;
                *state.unprivileged_by_client.entry(key_owned).or_insert(0) += 1;
                self.pool.cvar.notify_all();
                Ok(())
            }
            PermitKind::Unprivileged(old_key) => {
                if caller.is_privileged {
                    decrement_key_count(&mut state.unprivileged_by_client, old_key);
                    self.kind = PermitKind::Privileged;
                    state.active_unprivileged = state.active_unprivileged.saturating_sub(1);
                    drop(state);
                    self.pool.cvar.notify_all();
                    return Ok(());
                }
                let new_key = client_quota_key(&caller.principal);
                if old_key == new_key {
                    return Ok(());
                }
                let client_active = state
                    .unprivileged_by_client
                    .get(new_key)
                    .copied()
                    .unwrap_or(0);
                if client_active >= self.pool.max_per_unprivileged_client {
                    return Err(format!(
                        "per-client connection quota ({}/{}) exhausted for {new_key}",
                        client_active, self.pool.max_per_unprivileged_client
                    ));
                }
                decrement_key_count(&mut state.unprivileged_by_client, old_key);
                let new_key_owned = new_key.to_string();
                *state
                    .unprivileged_by_client
                    .entry(new_key_owned.clone())
                    .or_insert(0) += 1;
                self.kind = PermitKind::Unprivileged(new_key_owned);
                drop(state);
                self.pool.cvar.notify_all();
                Ok(())
            }
        }
    }
}

impl Drop for WorkerPermit {
    fn drop(&mut self) {
        let mut state = self.pool.state.lock().unwrap_or_else(|e| e.into_inner());
        state.active_total = state.active_total.saturating_sub(1);
        match self.kind {
            PermitKind::Privileged => {}
            PermitKind::Unprivileged(ref key) => {
                state.active_unprivileged = state.active_unprivileged.saturating_sub(1);
                decrement_key_count(&mut state.unprivileged_by_client, key);
            }
            PermitKind::Unidentified(ref pre_read_key) => {
                state.active_unidentified = state.active_unidentified.saturating_sub(1);
                if let Some(key) = pre_read_key.as_deref() {
                    decrement_key_count(&mut state.active_by_pre_read_key, key);
                }
            }
        }
        self.pool.cvar.notify_all();
    }
}

impl BoundedWorkerPool {
    fn new(
        max_workers: usize,
        privileged_reserved: usize,
        max_per_unprivileged_client: usize,
    ) -> Self {
        let max_workers = max_workers.max(1);
        let reserved = if max_workers <= 1 {
            0
        } else {
            privileged_reserved.min(max_workers - 1)
        };
        let max_unprivileged = max_workers - reserved;
        let max_per_client = max_per_unprivileged_client.clamp(1, max_unprivileged.max(1));
        Self {
            max_workers,
            max_unprivileged,
            max_per_unprivileged_client: max_per_client,
            state: Mutex::new(PoolState {
                active_total: 0,
                active_unprivileged: 0,
                active_unidentified: 0,
                unprivileged_by_client: HashMap::new(),
                active_by_pre_read_key: HashMap::new(),
            }),
            cvar: Condvar::new(),
        }
    }

    fn can_acquire(&self, state: &PoolState, kind: AcquireKind<'_>) -> bool {
        if state.active_total >= self.max_workers {
            return false;
        }
        match kind {
            AcquireKind::Privileged => true,
            AcquireKind::Unprivileged(key) => {
                if state
                    .active_unprivileged
                    .saturating_add(state.active_unidentified)
                    >= self.max_unprivileged
                {
                    return false;
                }
                let client_active = state.unprivileged_by_client.get(key).copied().unwrap_or(0);
                client_active < self.max_per_unprivileged_client
            }
            AcquireKind::Unidentified(pre_read_key) => {
                if state
                    .active_unprivileged
                    .saturating_add(state.active_unidentified)
                    >= self.max_unprivileged
                {
                    return false;
                }
                if let Some(key) = pre_read_key {
                    let key_active = state.active_by_pre_read_key.get(key).copied().unwrap_or(0);
                    if key_active >= self.max_per_unprivileged_client {
                        return false;
                    }
                }
                true
            }
        }
    }

    fn acquire_timeout(
        self: &Arc<Self>,
        caller: Option<&CallerIdentity>,
        pre_read_key: Option<&str>,
        timeout: Duration,
        clock: &dyn MonotonicClock,
        shutdown: &AtomicBool,
    ) -> Option<WorkerPermit> {
        const SHUTDOWN_SLICE: Duration = Duration::from_millis(25);
        let unpriv_key = caller.and_then(|id| {
            if id.is_privileged {
                None
            } else {
                Some(client_quota_key(&id.principal))
            }
        });
        let req_kind = match (caller, unpriv_key) {
            (Some(_), None) => AcquireKind::Privileged,
            (Some(_), Some(key)) => AcquireKind::Unprivileged(key),
            (None, _) => AcquireKind::Unidentified(pre_read_key),
        };
        let deadline = if timeout.is_zero() {
            None
        } else {
            clock.now().checked_add(timeout)
        };
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while !self.can_acquire(&state, req_kind) {
            if shutdown.load(Ordering::SeqCst) || timeout.is_zero() {
                return None;
            }
            let now = clock.now();
            if deadline.is_some_and(|dl| now >= dl) {
                return None;
            }
            let remaining = deadline.map_or(timeout, |dl| dl.saturating_duration_since(now));
            let wait_for = remaining.min(SHUTDOWN_SLICE);
            let (guard, _) = self
                .cvar
                .wait_timeout(state, wait_for)
                .unwrap_or_else(|e| e.into_inner());
            state = guard;
        }
        if shutdown.load(Ordering::SeqCst) {
            return None;
        }
        state.active_total += 1;
        let kind = match (caller, unpriv_key) {
            (Some(_), None) => PermitKind::Privileged,
            (Some(_), Some(key)) => {
                state.active_unprivileged += 1;
                let key_owned = key.to_string();
                *state
                    .unprivileged_by_client
                    .entry(key_owned.clone())
                    .or_insert(0) += 1;
                PermitKind::Unprivileged(key_owned)
            }
            (None, _) => {
                state.active_unidentified += 1;
                let owned_key = pre_read_key.map(str::to_string);
                if let Some(ref key) = owned_key {
                    *state.active_by_pre_read_key.entry(key.clone()).or_insert(0) += 1;
                }
                PermitKind::Unidentified(owned_key)
            }
        };
        Some(WorkerPermit {
            pool: Arc::clone(self),
            kind,
        })
    }
}

struct ClientDisconnectGuard<'a> {
    backend: &'a dyn UccdBackend,
    principal: Option<String>,
}

impl Drop for ClientDisconnectGuard<'_> {
    fn drop(&mut self) {
        if let Some(ref principal) = self.principal {
            self.backend.on_client_disconnected(principal);
        }
    }
}

struct ConnectionServeContext {
    backend: Arc<dyn UccdBackend>,
    shutdown: Arc<AtomicBool>,
    max_frame_bytes: usize,
    max_response_bytes: usize,
    first_frame_timeout: Duration,
    connection_timeout: Duration,
    clock: Arc<dyn MonotonicClock>,
}

impl ConnectionServeContext {
    fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }

    fn serve_connection<C: NamedPipeConnection>(
        &self,
        conn: &mut C,
        mut permit: Option<&mut WorkerPermit>,
    ) -> Result<(usize, usize), NamedPipeError> {
        let mut caller: Option<CallerIdentity> = None;
        let mut disconnect_guard = ClientDisconnectGuard {
            backend: self.backend.as_ref(),
            principal: None,
        };
        let mut requests_served = 0usize;
        let mut rejected_frames = 0usize;
        let mut received_first_frame = false;
        let started_at = self.clock.now();
        let mut last_activity_at = started_at;

        while !self.is_shutdown() {
            let idle_remaining = self
                .connection_timeout
                .saturating_sub(self.clock.elapsed_since(last_activity_at));
            let read_timeout = if received_first_frame {
                idle_remaining
            } else {
                let first_frame_remaining = self
                    .first_frame_timeout
                    .saturating_sub(self.clock.elapsed_since(started_at));
                idle_remaining.min(first_frame_remaining)
            };
            if read_timeout.is_zero() {
                tracing::warn!(
                    "Closing Named Pipe connection after reaching {} timeout ({:?})",
                    if received_first_frame {
                        "idle"
                    } else {
                        "first-frame"
                    },
                    if received_first_frame {
                        self.connection_timeout
                    } else {
                        self.first_frame_timeout
                    }
                );
                break;
            }
            conn.set_io_timeout(read_timeout);
            match conn.read_frame(self.max_frame_bytes) {
                Ok(None) => break,
                Ok(Some(raw_frame)) => {
                    let frame_caller = conn.caller_identity()?;
                    let caller_ref = match caller {
                        Some(ref expected) => {
                            if frame_caller != *expected {
                                tracing::warn!(
                                    "Closing Named Pipe connection: caller identity or authority changed between frames ('{}' {:?} -> '{}' {:?})",
                                    expected.principal,
                                    expected.windows_authority,
                                    frame_caller.principal,
                                    frame_caller.windows_authority
                                );
                                return Err(NamedPipeError::Io(format!(
                                    "pipe caller identity changed between frames ('{}' -> '{}')",
                                    expected.principal, frame_caller.principal
                                )));
                            }
                            expected
                        }
                        None => {
                            if let Some(p) = permit.as_deref_mut() {
                                if let Err(reason) = p.classify(&frame_caller) {
                                    tracing::warn!(
                                        "Closing Named Pipe connection for '{}': {reason}",
                                        frame_caller.principal
                                    );
                                    rejected_frames += 1;
                                    let resp = IpcResponse::failure(
                                        0,
                                        format!("connection quota exceeded: {reason}"),
                                    );
                                    if let Ok(wire) = encode_frame(&resp) {
                                        let write_remaining =
                                            self.connection_timeout.saturating_sub(
                                                self.clock.elapsed_since(last_activity_at),
                                            );
                                        if !write_remaining.is_zero() {
                                            conn.set_io_timeout(write_remaining);
                                            let _ = conn.write_frame(&wire);
                                        }
                                    }
                                    break;
                                }
                            }
                            disconnect_guard.principal = Some(frame_caller.principal.clone());
                            caller.insert(frame_caller)
                        }
                    };
                    let resp = match decode_frame_bounded::<IpcRequest>(
                        &raw_frame,
                        self.max_frame_bytes,
                    ) {
                        Ok(req) => {
                            received_first_frame = true;
                            requests_served += 1;
                            let ingress_now = self.clock.now();
                            last_activity_at = ingress_now;
                            dispatch_json_rpc_with_identity_and_clock(
                                self.backend.as_ref(),
                                &req,
                                caller_ref,
                                self.clock.as_ref(),
                                ingress_now,
                            )
                        }
                        Err(err) => {
                            rejected_frames += 1;
                            IpcResponse::failure(0, format!("invalid IPC frame: {err}"))
                        }
                    };
                    let mut wire = encode_frame(&resp)
                        .map_err(|e| NamedPipeError::InvalidFrame(e.to_string()))?;
                    let payload_len = wire
                        .strip_suffix("\r\n")
                        .or_else(|| wire.strip_suffix('\n'))
                        .unwrap_or(&wire)
                        .len();
                    if payload_len > self.max_response_bytes {
                        let err_resp = IpcResponse::failure(
                            resp.id,
                            format!(
                                "IPC response exceeds maximum size of {} bytes (got {payload_len} bytes)",
                                self.max_response_bytes
                            ),
                        );
                        wire = encode_frame(&err_resp)
                            .map_err(|e| NamedPipeError::InvalidFrame(e.to_string()))?;
                    }
                    let write_remaining = self
                        .connection_timeout
                        .saturating_sub(self.clock.elapsed_since(last_activity_at));
                    if write_remaining.is_zero() {
                        tracing::warn!(
                            "Closing Named Pipe connection after reaching idle timeout {:?} before writing response",
                            self.connection_timeout
                        );
                        break;
                    }
                    conn.set_io_timeout(write_remaining);
                    match conn.write_frame(&wire) {
                        Ok(()) => {}
                        Err(NamedPipeError::Disconnected) => break,
                        Err(err) => return Err(err),
                    }
                }
                Err(NamedPipeError::FrameTooLarge { actual, max }) => {
                    rejected_frames += 1;
                    let resp = IpcResponse::failure(
                        0,
                        format!(
                            "IPC frame exceeds maximum size of {max} bytes (got {actual} bytes)"
                        ),
                    );
                    let wire = encode_frame(&resp)
                        .map_err(|e| NamedPipeError::InvalidFrame(e.to_string()))?;
                    let write_remaining = self
                        .connection_timeout
                        .saturating_sub(self.clock.elapsed_since(last_activity_at));
                    if !write_remaining.is_zero() {
                        conn.set_io_timeout(write_remaining);
                        let _ = conn.write_frame(&wire);
                    }
                    break;
                }
                Err(NamedPipeError::Disconnected) => break,
                Err(err) => return Err(err),
            }
        }

        drop(disconnect_guard);
        Ok((requests_served, rejected_frames))
    }
}

/// Framed JSON-RPC server running over any [`NamedPipeTransport`].
pub struct NamedPipeServer<T: NamedPipeTransport> {
    transport: T,
    backend: Arc<dyn UccdBackend>,
    shutdown: Arc<AtomicBool>,
    max_frame_bytes: usize,
    max_response_bytes: usize,
    max_workers: usize,
    privileged_reserved_workers: usize,
    max_connections_per_unprivileged_client: usize,
    worker_acquire_timeout: Duration,
    first_frame_timeout: Duration,
    connection_timeout: Duration,
    worker_shutdown_timeout: Duration,
    clock: Arc<dyn MonotonicClock>,
}

impl<T: NamedPipeTransport> NamedPipeServer<T> {
    /// Creates a new server bound to `transport` and `backend` using [`MAX_IPC_FRAME_BYTES`].
    pub fn new(transport: T, backend: Arc<dyn UccdBackend>) -> Self {
        Self::with_shutdown_flag(transport, backend, Arc::new(AtomicBool::new(false)))
    }

    /// Creates a new server sharing an externally controlled `shutdown` flag.
    pub fn with_shutdown_flag(
        transport: T,
        backend: Arc<dyn UccdBackend>,
        shutdown: Arc<AtomicBool>,
    ) -> Self {
        Self {
            transport,
            backend,
            shutdown,
            max_frame_bytes: MAX_IPC_FRAME_BYTES,
            max_response_bytes: MAX_IPC_RESPONSE_BYTES,
            max_workers: DEFAULT_MAX_PIPE_WORKERS,
            privileged_reserved_workers: DEFAULT_PRIVILEGED_RESERVED_WORKERS,
            max_connections_per_unprivileged_client:
                DEFAULT_MAX_CONNECTIONS_PER_UNPRIVILEGED_CLIENT,
            worker_acquire_timeout: DEFAULT_WORKER_ACQUIRE_TIMEOUT,
            first_frame_timeout: Duration::from_millis(u64::from(FIRST_FRAME_IO_TIMEOUT_MS)),
            connection_timeout: DEFAULT_CONNECTION_TIMEOUT,
            worker_shutdown_timeout: DEFAULT_WORKER_SHUTDOWN_TIMEOUT,
            clock: default_clock(),
        }
    }

    /// Injects a custom monotonic clock (for deterministic timeout testing).
    pub fn with_clock(mut self, clock: Arc<dyn MonotonicClock>) -> Self {
        self.clock = clock;
        self
    }

    /// Configures bounded worker concurrency and timeouts for this server.
    pub fn with_worker_limits(
        mut self,
        max_workers: usize,
        worker_acquire_timeout: Duration,
        connection_timeout: Duration,
    ) -> Self {
        self.max_workers = max_workers.max(1);
        self.privileged_reserved_workers = default_privileged_reserved(self.max_workers);
        self.worker_acquire_timeout = worker_acquire_timeout;
        self.connection_timeout = connection_timeout;
        self
    }

    /// Configures privileged slot reservation, per-unprivileged-client connection limit,
    /// and first-frame read timeout.
    pub fn with_connection_quotas(
        mut self,
        privileged_reserved_workers: usize,
        max_connections_per_unprivileged_client: usize,
        first_frame_timeout: Duration,
    ) -> Self {
        self.privileged_reserved_workers = privileged_reserved_workers;
        self.max_connections_per_unprivileged_client =
            max_connections_per_unprivileged_client.max(1);
        self.first_frame_timeout = first_frame_timeout;
        self
    }

    /// Configures the bounded deadline for joining active IPC worker threads during shutdown (`UCC-18`).
    pub fn with_worker_shutdown_timeout(mut self, timeout: Duration) -> Self {
        self.worker_shutdown_timeout = timeout;
        self
    }

    fn connection_context(&self) -> ConnectionServeContext {
        ConnectionServeContext {
            backend: Arc::clone(&self.backend),
            shutdown: Arc::clone(&self.shutdown),
            max_frame_bytes: self.max_frame_bytes,
            max_response_bytes: self.max_response_bytes,
            first_frame_timeout: self.first_frame_timeout,
            connection_timeout: self.connection_timeout,
            clock: Arc::clone(&self.clock),
        }
    }

    /// Returns a cloned handle to the server's cooperative shutdown flag.
    pub fn shutdown_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shutdown)
    }

    /// Signals the server loop to stop accepting and processing further requests.
    pub fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.transport.signal_shutdown();
    }

    /// Returns `true` if shutdown has been requested.
    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }

    /// Returns a reference to the underlying transport.
    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// Pre-binds the transport's initial listening endpoint before signaling readiness
    /// (e.g. `SERVICE_RUNNING`).
    pub fn prepare_listener(&self) -> Result<(), NamedPipeError> {
        if self.is_shutdown() {
            self.transport.signal_shutdown();
            return Err(NamedPipeError::Shutdown);
        }
        self.transport.prepare_listener()
    }

    /// Serves all frames on a single client connection until EOF, shutdown, timeout, or error.
    ///
    /// Guarantees `backend.on_client_disconnected(&caller.principal)` is invoked when the
    /// connection terminates (preventing `RegisterPowerRequest` leaks).
    ///
    /// Returns `(requests_served, rejected_frames)`.
    pub fn serve_connection(
        &self,
        conn: &mut T::Connection,
    ) -> Result<(usize, usize), NamedPipeError> {
        let ctx = self.connection_context();
        ctx.serve_connection(conn, None)
    }

    /// Accepts and serves connections in a bounded worker pool until shutdown is requested
    /// or the transport drains, then performs a bounded join on active IPC worker threads
    /// (`UCC-18`) so hung workers cannot delay P0 hardware handoff indefinitely.
    pub fn run_until_shutdown(&self) -> Result<ServerStats, NamedPipeError> {
        struct WorkerDoneGuard {
            id: usize,
            tx: std::sync::mpsc::Sender<usize>,
        }

        impl Drop for WorkerDoneGuard {
            fn drop(&mut self) {
                let _ = self.tx.send(self.id);
            }
        }

        let connections_served = AtomicUsize::new(0);
        let requests_served = Arc::new(AtomicUsize::new(0));
        let rejected_frames = Arc::new(AtomicUsize::new(0));
        let pool = Arc::new(BoundedWorkerPool::new(
            self.max_workers,
            self.privileged_reserved_workers,
            self.max_connections_per_unprivileged_client,
        ));
        let serve_ctx = Arc::new(self.connection_context());
        const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(50);
        const ACCEPT_ERROR_BACKOFF_SLICE: Duration = Duration::from_millis(10);
        const MAX_CONSECUTIVE_ACCEPT_ERRORS: usize = 64;
        const WORKER_JOIN_POLL_SLICE: Duration = Duration::from_millis(25);

        let mut accept_err: Option<NamedPipeError> = None;
        let mut consecutive_accept_errors: usize = 0;

        let (done_tx, done_rx) = std::sync::mpsc::channel::<usize>();
        let mut active_workers: HashMap<usize, std::thread::JoinHandle<()>> = HashMap::new();
        let mut next_worker_id: usize = 0;

        let reap_completed =
            |done_rx: &std::sync::mpsc::Receiver<usize>,
             workers: &mut HashMap<usize, std::thread::JoinHandle<()>>| {
                while let Ok(worker_id) = done_rx.try_recv() {
                    if let Some(handle) = workers.remove(&worker_id) {
                        if let Err(err) = handle.join() {
                            tracing::error!(panic = %crate::format_panic_payload(err), "Named pipe worker thread panicked");
                        }
                    }
                }
            };

        while !self.is_shutdown() {
            reap_completed(&done_rx, &mut active_workers);
            let conn = match self.transport.accept_with_shutdown(&self.shutdown) {
                Ok(Some(c)) => {
                    consecutive_accept_errors = 0;
                    c
                }
                Ok(None) => break,
                Err(err) => {
                    if err.is_fatal_accept_error() {
                        accept_err = Some(err);
                        self.request_shutdown();
                        break;
                    }
                    consecutive_accept_errors += 1;
                    if consecutive_accept_errors >= MAX_CONSECUTIVE_ACCEPT_ERRORS {
                        tracing::error!(
                            "Named Pipe accept_with_shutdown failed {consecutive_accept_errors} consecutive times; shutting down server: {err}"
                        );
                        accept_err = Some(err);
                        self.request_shutdown();
                        break;
                    }
                    tracing::warn!(
                        "Transient Named Pipe accept_with_shutdown error ({consecutive_accept_errors}/{MAX_CONSECUTIVE_ACCEPT_ERRORS}); retrying after {:?}: {err}",
                        ACCEPT_ERROR_BACKOFF
                    );
                    let mut slept = Duration::ZERO;
                    while slept < ACCEPT_ERROR_BACKOFF && !self.is_shutdown() {
                        let step = ACCEPT_ERROR_BACKOFF
                            .saturating_sub(slept)
                            .min(ACCEPT_ERROR_BACKOFF_SLICE);
                        std::thread::sleep(step);
                        slept += step;
                    }
                    continue;
                }
            };
            let pre_caller = conn.pre_read_caller_identity();
            let pre_key = if pre_caller.is_none() {
                conn.pre_read_client_key()
            } else {
                None
            };
            let acquire_timeout = if pre_caller.as_ref().is_some_and(|id| id.is_privileged) {
                self.worker_acquire_timeout
            } else {
                self.worker_acquire_timeout
                    .min(UNPRIVILEGED_OVERFLOW_ACQUIRE_TIMEOUT)
            };
            let Some(mut permit) = pool.acquire_timeout(
                pre_caller.as_ref(),
                pre_key.as_deref(),
                acquire_timeout,
                self.clock.as_ref(),
                self.shutdown.as_ref(),
            ) else {
                if self.is_shutdown() {
                    drop(conn);
                    break;
                }
                if let Some(ref id) = pre_caller {
                    tracing::warn!(
                        "Dropping Named Pipe connection for '{}': worker/quota limit reached (max_workers={}, reserved_privileged={}, max_per_unprivileged_client={}) after {:?}",
                        id.principal,
                        self.max_workers,
                        self.privileged_reserved_workers,
                        self.max_connections_per_unprivileged_client,
                        acquire_timeout
                    );
                } else if let Some(ref key) = pre_key {
                    tracing::warn!(
                        "Dropping unidentified Named Pipe connection for '{}': unidentified/unprivileged quota limit reached (max_workers={}, reserved_privileged={}, max_per_unprivileged_client={}) after {:?}",
                        key,
                        self.max_workers,
                        self.privileged_reserved_workers,
                        self.max_connections_per_unprivileged_client,
                        acquire_timeout
                    );
                } else {
                    tracing::warn!(
                        "Dropping unidentified Named Pipe connection: bounded worker pool ({}) unidentified/unprivileged quota saturated after {:?}",
                        self.max_workers,
                        acquire_timeout
                    );
                }
                drop(conn);
                continue;
            };

            let worker_id = next_worker_id;
            next_worker_id = next_worker_id.wrapping_add(1);
            let worker_ctx = Arc::clone(&serve_ctx);
            let req_counter = Arc::clone(&requests_served);
            let rej_counter = Arc::clone(&rejected_frames);
            let worker_done_tx = done_tx.clone();
            let spawn_res = std::thread::Builder::new()
                .name("uccd-pipe-worker".to_string())
                .spawn(move || {
                    let _done_guard = WorkerDoneGuard {
                        id: worker_id,
                        tx: worker_done_tx,
                    };
                    let mut conn = conn;
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        worker_ctx.serve_connection(&mut conn, Some(&mut permit))
                    }));
                    drop(permit);
                    match outcome {
                        Ok(Ok((reqs, rejected))) => {
                            req_counter.fetch_add(reqs, Ordering::Relaxed);
                            rej_counter.fetch_add(rejected, Ordering::Relaxed);
                        }
                        Ok(Err(err)) => {
                            tracing::warn!(
                                "Named Pipe client session terminated with error: {err}"
                            );
                        }
                        Err(payload) => {
                            let msg = crate::panic_payload_str(payload.as_ref());
                            tracing::error!(
                                "Named Pipe worker thread panicked while serving client session: {msg}"
                            );
                        }
                    }
                });
            match spawn_res {
                Ok(handle) => {
                    active_workers.insert(worker_id, handle);
                    connections_served.fetch_add(1, Ordering::Relaxed);
                }
                Err(err) => {
                    tracing::error!("Failed to spawn Named Pipe worker thread: {err}");
                }
            }
        }

        drop(done_tx);
        if self.is_shutdown() {
            self.transport.signal_shutdown();
        }

        let join_deadline = self.clock.now().checked_add(self.worker_shutdown_timeout);
        while !active_workers.is_empty() {
            reap_completed(&done_rx, &mut active_workers);
            if active_workers.is_empty() {
                break;
            }
            let remaining = match join_deadline {
                Some(dl) => dl.saturating_duration_since(self.clock.now()),
                None => self.worker_shutdown_timeout,
            };
            if remaining.is_zero() {
                break;
            }
            match done_rx.recv_timeout(remaining.min(WORKER_JOIN_POLL_SLICE)) {
                Ok(worker_id) => {
                    if let Some(handle) = active_workers.remove(&worker_id) {
                        if let Err(err) = handle.join() {
                            tracing::error!(panic = %crate::format_panic_payload(err), "Named pipe worker thread panicked");
                        }
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    reap_completed(&done_rx, &mut active_workers);
                    for (_, handle) in active_workers.drain() {
                        if let Err(err) = handle.join() {
                            tracing::error!(panic = %crate::format_panic_payload(err), "Named pipe worker thread panicked");
                        }
                    }
                    break;
                }
            }
        }
        reap_completed(&done_rx, &mut active_workers);

        let unjoined_workers = active_workers.len();
        if unjoined_workers > 0 {
            tracing::warn!(
                unjoined_workers,
                timeout_ms = u64::try_from(self.worker_shutdown_timeout.as_millis()).unwrap_or(u64::MAX),
                "Named Pipe server shutdown deadline expired with active IPC workers still running; returning to allow P0 hardware handoff"
            );
        }
        drop(active_workers);

        if let Some(err) = accept_err {
            return Err(err);
        }

        Ok(ServerStats {
            connections_served: connections_served.load(Ordering::Relaxed),
            requests_served: requests_served.load(Ordering::Relaxed),
            rejected_frames: rejected_frames.load(Ordering::Relaxed),
            unjoined_workers,
        })
    }
}

#[cfg(windows)]
mod win32 {
    use super::*;
    use std::ffi::c_void;
    use std::ptr;

    const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
    const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
    const PIPE_TYPE_MESSAGE: u32 = 0x0000_0004;
    const PIPE_READMODE_MESSAGE: u32 = 0x0000_0002;
    const PIPE_WAIT: u32 = 0x0000_0000;
    const PIPE_REJECT_REMOTE_CLIENTS: u32 = 0x0000_0008;
    const PIPE_UNLIMITED_INSTANCES: u32 = 255;
    const SDDL_REVISION_1: u32 = 1;
    const ERROR_PIPE_CONNECTED: u32 = 535;
    const ERROR_BROKEN_PIPE: u32 = 109;
    const ERROR_NO_DATA: u32 = 232;
    const ERROR_MORE_DATA: u32 = 234;
    const PIPE_CLIENT_ACCESS: u32 = 0x0012_019b;
    const OPEN_EXISTING: u32 = 3;
    const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;
    const SECURITY_IDENTIFICATION_FLAG: u32 = 0x0001_0000;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_USER_CLASS: u32 = 1;
    const TOKEN_GROUPS_CLASS: u32 = 2;
    const TOKEN_IMPERSONATION_LEVEL_CLASS: u32 = 9;
    const TOKEN_STATISTICS_CLASS: u32 = 10;
    const TOKEN_SESSION_ID_CLASS: u32 = 12;
    const TOKEN_INTEGRITY_LEVEL_CLASS: u32 = 25;
    const SE_GROUP_ENABLED: u32 = 0x0000_0004;
    const SE_GROUP_USE_FOR_DENY_ONLY: u32 = 0x0000_0010;
    const SECURITY_IDENTIFICATION: u32 = 1;
    const WIN_INTERACTIVE_SID: u32 = 11;
    const WIN_BUILTIN_ADMINISTRATORS_SID: u32 = 26;
    const WIN_LOCAL_SYSTEM_SID: u32 = 22;

    fn invalid_handle_value() -> *mut c_void {
        (-1isize) as *mut c_void
    }

    #[allow(dead_code)]
    #[repr(C)]
    struct SecurityAttributes {
        n_length: u32,
        lp_security_descriptor: *mut c_void,
        b_inherit_handle: i32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateNamedPipeW(
            lp_name: *const u16,
            dw_open_mode: u32,
            dw_pipe_mode: u32,
            n_max_instances: u32,
            n_out_buffer_size: u32,
            n_in_buffer_size: u32,
            n_default_time_out: u32,
            lp_security_attributes: *const SecurityAttributes,
        ) -> *mut c_void;
        fn ConnectNamedPipe(h_named_pipe: *mut c_void, lp_overlapped: *mut c_void) -> i32;
        fn DisconnectNamedPipe(h_named_pipe: *mut c_void) -> i32;
        fn ReadFile(
            h_file: *mut c_void,
            lp_buffer: *mut c_void,
            n_number_of_bytes_to_read: u32,
            lp_number_of_bytes_read: *mut u32,
            lp_overlapped: *mut c_void,
        ) -> i32;
        fn WriteFile(
            h_file: *mut c_void,
            lp_buffer: *const c_void,
            n_number_of_bytes_to_write: u32,
            lp_number_of_bytes_written: *mut u32,
            lp_overlapped: *mut c_void,
        ) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const SecurityAttributes,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut c_void,
        ) -> *mut c_void;
        fn GetNamedPipeClientProcessId(
            h_named_pipe: *mut c_void,
            client_process_id: *mut u32,
        ) -> i32;
        fn GetNamedPipeServerProcessId(
            h_named_pipe: *mut c_void,
            server_process_id: *mut u32,
        ) -> i32;
        fn OpenProcess(
            dw_desired_access: u32,
            b_inherit_handle: i32,
            dw_process_id: u32,
        ) -> *mut c_void;
        fn GetCurrentThread() -> *mut c_void;
        fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
        fn GetLastError() -> u32;
        fn GetFileType(h_file: *mut c_void) -> u32;
        fn CreateEventW(
            lp_event_attributes: *const SecurityAttributes,
            b_manual_reset: i32,
            b_initial_state: i32,
            lp_name: *const u16,
        ) -> *mut c_void;
        fn SetEvent(h_event: *mut c_void) -> i32;
        fn ResetEvent(h_event: *mut c_void) -> i32;
        fn WaitForMultipleObjects(
            n_count: u32,
            lp_handles: *const *mut c_void,
            b_wait_all: i32,
            dw_milliseconds: u32,
        ) -> u32;
        fn GetOverlappedResult(
            h_file: *mut c_void,
            lp_overlapped: *mut Overlapped,
            lp_number_of_bytes_transferred: *mut u32,
            b_wait: i32,
        ) -> i32;
        fn CancelIoEx(h_file: *mut c_void, lp_overlapped: *mut Overlapped) -> i32;
        fn WaitNamedPipeW(lp_named_pipe_name: *const u16, n_time_out: u32) -> i32;
        fn SetNamedPipeHandleState(
            h_named_pipe: *mut c_void,
            lp_mode: *const u32,
            lp_max_collection_count: *const u32,
            lp_collect_data_timeout: *const u32,
        ) -> i32;
        fn WTSGetActiveConsoleSessionId() -> u32;
    }

    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    const ERROR_IO_PENDING: u32 = 997;
    const ERROR_OPERATION_ABORTED: u32 = 995;
    const ERROR_PIPE_BUSY: u32 = 231;
    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_TIMEOUT: u32 = 258;
    const WAIT_FAILED: u32 = 0xFFFF_FFFF;
    const INFINITE_WAIT_MS: u32 = 0xFFFF_FFFF;
    const SERVER_IO_TIMEOUT_MS: u32 = 30_000;

    #[allow(dead_code)]
    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        h_event: *mut c_void,
    }

    impl Overlapped {
        fn with_event(event: *mut c_void) -> Self {
            Self {
                internal: 0,
                internal_high: 0,
                offset: 0,
                offset_high: 0,
                h_event: event,
            }
        }
    }

    fn create_manual_reset_event() -> Result<Win32Handle, NamedPipeError> {
        // SAFETY: Valid null-name manual-reset event creation.
        let raw = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        Win32Handle::new(raw).ok_or_else(|| {
            // SAFETY: `GetLastError` reads the calling thread's Win32 last-error code with no pointer invariants.
            let err = unsafe { GetLastError() };
            NamedPipeError::Io(format!("CreateEventW failed (Win32 error {err})"))
        })
    }

    enum OverlappedWait {
        Completed(u32),
        MoreData(u32),
        Shutdown,
        TimedOut,
        Disconnected,
        Error(u32),
    }

    const ACCEPT_POLL_INTERVAL_MS: u32 = 25;

    fn wait_overlapped_io(
        handle: *mut c_void,
        ov: *mut Overlapped,
        io_event: *mut c_void,
        shutdown_event: Option<*mut c_void>,
        timeout_ms: u32,
    ) -> OverlappedWait {
        let mut handles = [io_event, ptr::null_mut()];
        let count = if let Some(sh) = shutdown_event {
            handles[1] = sh;
            2
        } else {
            1
        };
        let bounded_timeout_ms = timeout_ms.min(INFINITE_WAIT_MS - 1);
        // SAFETY: `handles[..count]` are valid kernel event handles.
        let wait_res =
            unsafe { WaitForMultipleObjects(count, handles.as_ptr(), 0, bounded_timeout_ms) };
        // SAFETY: `GetLastError` reads the calling thread's Win32 last-error code with no pointer invariants.
        let wait_err = unsafe { GetLastError() };
        if wait_res == WAIT_OBJECT_0 {
            let mut transferred: u32 = 0;
            // SAFETY: `ov` is the pending OVERLAPPED structure for `handle`.
            let ok = unsafe { GetOverlappedResult(handle, ov, &mut transferred, 1) };
            if ok != 0 {
                return OverlappedWait::Completed(transferred);
            }
            // SAFETY: `GetLastError` reads the calling thread's Win32 last-error code with no pointer invariants.
            let err = unsafe { GetLastError() };
            return match err {
                ERROR_MORE_DATA => OverlappedWait::MoreData(transferred),
                ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_OPERATION_ABORTED => {
                    OverlappedWait::Disconnected
                }
                other => OverlappedWait::Error(other),
            };
        }
        // Cancel pending I/O and ALWAYS wait for GetOverlappedResult(..., 1) before returning.
        let mut transferred: u32 = 0;
        // SAFETY: `handle` is an open overlapped pipe handle and `ov` points to a live `Overlapped` struct; blocking `GetOverlappedResult(..., 1)` drains pending I/O before returning.
        let ok = unsafe {
            CancelIoEx(handle, ov);
            GetOverlappedResult(handle, ov, &mut transferred, 1)
        };
        if ok != 0 {
            return OverlappedWait::Completed(transferred);
        }
        // SAFETY: `GetLastError` reads the calling thread's Win32 last-error code with no pointer invariants.
        let ov_err = unsafe { GetLastError() };
        if count == 2 && wait_res == WAIT_OBJECT_0 + 1 {
            OverlappedWait::Shutdown
        } else if wait_res == WAIT_TIMEOUT {
            OverlappedWait::TimedOut
        } else if ov_err == ERROR_MORE_DATA {
            OverlappedWait::MoreData(transferred)
        } else if matches!(ov_err, ERROR_BROKEN_PIPE | ERROR_NO_DATA) {
            OverlappedWait::Disconnected
        } else if wait_res == WAIT_FAILED {
            OverlappedWait::Error(wait_err)
        } else {
            OverlappedWait::Error(ov_err)
        }
    }

    fn wait_overlapped_accept(
        handle: *mut c_void,
        ov: *mut Overlapped,
        io_event: *mut c_void,
        shutdown_event: *mut c_void,
        shutdown: Option<&AtomicBool>,
        poll_ms: u32,
    ) -> OverlappedWait {
        let handles = [io_event, shutdown_event];
        loop {
            // SAFETY: `handles` are valid kernel event handles.
            let wait_res = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, poll_ms) };
            // SAFETY: `GetLastError` reads the calling thread's Win32 last-error code with no pointer invariants.
            let wait_err = unsafe { GetLastError() };
            if wait_res == WAIT_OBJECT_0 {
                let mut transferred: u32 = 0;
                // SAFETY: `ov` is the pending OVERLAPPED structure for `handle`.
                let ok = unsafe { GetOverlappedResult(handle, ov, &mut transferred, 1) };
                if ok != 0 {
                    return OverlappedWait::Completed(transferred);
                }
                // SAFETY: `GetLastError` reads the calling thread's Win32 last-error code with no pointer invariants.
                let err = unsafe { GetLastError() };
                return match err {
                    ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_OPERATION_ABORTED => {
                        OverlappedWait::Disconnected
                    }
                    other => OverlappedWait::Error(other),
                };
            }
            if wait_res == WAIT_TIMEOUT {
                if !shutdown.is_some_and(|s| s.load(Ordering::SeqCst)) {
                    // Keep the pending ConnectNamedPipe active without cancelling on poll timeout.
                    continue;
                }
                // Real shutdown requested: cancel pending I/O and drain GetOverlappedResult.
                let mut transferred: u32 = 0;
                // SAFETY: `handle` is an open overlapped pipe handle and `ov` points to a live `Overlapped` struct; blocking `GetOverlappedResult(..., 1)` drains pending I/O before returning.
                let ok = unsafe {
                    CancelIoEx(handle, ov);
                    GetOverlappedResult(handle, ov, &mut transferred, 1)
                };
                if ok != 0 {
                    // SAFETY: `handle` is a valid, open server named-pipe handle.
                    unsafe {
                        DisconnectNamedPipe(handle);
                    }
                }
                return OverlappedWait::Shutdown;
            }
            // Shutdown event signaled or WaitForMultipleObjects failed: cancel pending I/O
            // and ALWAYS wait for GetOverlappedResult(..., 1) before returning.
            let mut transferred: u32 = 0;
            // SAFETY: `handle` is an open overlapped pipe handle and `ov` points to a live `Overlapped` struct; blocking `GetOverlappedResult(..., 1)` drains pending I/O before returning.
            let ok = unsafe {
                CancelIoEx(handle, ov);
                GetOverlappedResult(handle, ov, &mut transferred, 1)
            };
            if wait_res == WAIT_OBJECT_0 + 1 {
                if ok != 0 {
                    // SAFETY: `handle` is a valid, open server named-pipe handle.
                    unsafe {
                        DisconnectNamedPipe(handle);
                    }
                }
                return OverlappedWait::Shutdown;
            }
            if ok != 0 {
                // ConnectNamedPipe completed concurrently before CancelIoEx took effect.
                return OverlappedWait::Completed(transferred);
            }
            // SAFETY: `GetLastError` reads the calling thread's Win32 last-error code with no pointer invariants.
            let ov_err = unsafe { GetLastError() };
            if ov_err == ERROR_OPERATION_ABORTED
                && shutdown.is_some_and(|s| s.load(Ordering::SeqCst))
            {
                return OverlappedWait::Shutdown;
            }
            if matches!(ov_err, ERROR_BROKEN_PIPE | ERROR_NO_DATA) {
                return OverlappedWait::Disconnected;
            }
            return if wait_res == WAIT_FAILED {
                OverlappedWait::Error(wait_err)
            } else {
                OverlappedWait::Error(ov_err)
            };
        }
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            string_security_descriptor: *const u16,
            string_sd_revision: u32,
            security_descriptor: *mut *mut c_void,
            security_descriptor_size: *mut u32,
        ) -> i32;
        fn ConvertSidToStringSidW(sid: *const c_void, string_sid: *mut *mut u16) -> i32;
        fn ImpersonateNamedPipeClient(h_named_pipe: *mut c_void) -> i32;
        fn RevertToSelf() -> i32;
        fn CreateWellKnownSid(
            well_known_sid_type: u32,
            domain_sid: *const c_void,
            p_sid: *mut c_void,
            cb_sid: *mut u32,
        ) -> i32;
        fn OpenProcessToken(
            process_handle: *mut c_void,
            desired_access: u32,
            token_handle: *mut *mut c_void,
        ) -> i32;
        fn OpenThreadToken(
            thread_handle: *mut c_void,
            desired_access: u32,
            open_as_self: i32,
            token_handle: *mut *mut c_void,
        ) -> i32;
        fn EqualSid(p_sid1: *const c_void, p_sid2: *const c_void) -> i32;
        fn GetTokenInformation(
            token_handle: *mut c_void,
            token_information_class: u32,
            token_information: *mut c_void,
            token_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
        fn CheckTokenMembership(
            token_handle: *mut c_void,
            sid_to_check: *const c_void,
            is_member: *mut i32,
        ) -> i32;
        fn IsValidSid(p_sid: *const c_void) -> i32;
        fn GetSidSubAuthorityCount(p_sid: *const c_void) -> *mut u8;
        fn GetSidSubAuthority(p_sid: *const c_void, n_sub_authority: u32) -> *mut u32;
        fn GetSecurityInfo(
            handle: *mut c_void,
            object_type: u32,
            security_info: u32,
            ppsid_owner: *mut *mut c_void,
            ppsid_group: *mut *mut c_void,
            pp_dacl: *mut *mut c_void,
            pp_sacl: *mut *mut c_void,
            pp_security_descriptor: *mut *mut c_void,
        ) -> u32;
    }

    use crate::encode_wide;

    /// RAII wrapper ensuring Win32 `HANDLE` values are always closed on drop.
    struct Win32Handle(*mut c_void);

    // SAFETY: Win32 pipe and event handles are kernel objects safe to send across threads.
    unsafe impl Send for Win32Handle {}
    // SAFETY: Win32 pipe and event handles are kernel objects safe to share across threads.
    unsafe impl Sync for Win32Handle {}

    impl Win32Handle {
        fn new(raw: *mut c_void) -> Option<Self> {
            if raw.is_null() || raw == invalid_handle_value() {
                None
            } else {
                Some(Self(raw))
            }
        }

        fn as_raw(&self) -> *mut c_void {
            self.0
        }
    }

    impl Drop for Win32Handle {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != invalid_handle_value() {
                // SAFETY: `self.0` is a valid owned handle acquired from Win32 APIs.
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    /// RAII wrapper ensuring `SECURITY_DESCRIPTOR` memory allocated by
    /// `ConvertStringSecurityDescriptorToSecurityDescriptorW` is freed via `LocalFree`.
    struct SecurityDescriptorGuard(*mut c_void);

    impl SecurityDescriptorGuard {
        fn from_sddl(sddl: &str) -> Result<Self, NamedPipeError> {
            let wide = encode_wide(sddl);
            let mut sd: *mut c_void = ptr::null_mut();
            let mut sd_size: u32 = 0;
            // SAFETY: `wide` is null-terminated UTF-16; output pointers are valid stack locals.
            let ok = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    wide.as_ptr(),
                    SDDL_REVISION_1,
                    &mut sd,
                    &mut sd_size,
                )
            };
            if ok == 0 || sd.is_null() {
                // SAFETY: `GetLastError` reads the calling thread's Win32 last-error code with no pointer invariants.
                let err = unsafe { GetLastError() };
                return Err(NamedPipeError::Io(format!(
                    "SDDL conversion failed (Win32 error {err})"
                )));
            }
            Ok(Self(sd))
        }

        fn as_ptr(&self) -> *mut c_void {
            self.0
        }
    }

    impl Drop for SecurityDescriptorGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by SDDL conversion; free via LocalFree.
                unsafe {
                    LocalFree(self.0);
                }
            }
        }
    }

    fn create_well_known_sid(well_known_sid: u32) -> Option<[u32; 17]> {
        let mut sid_buf = [0u32; 17];
        let mut sid_len = u32::try_from(std::mem::size_of_val(&sid_buf)).unwrap_or(68);
        // SAFETY: `sid_buf` is 4-byte aligned and 68 bytes (SECURITY_MAX_SID_SIZE).
        let created = unsafe {
            CreateWellKnownSid(
                well_known_sid,
                ptr::null(),
                sid_buf.as_mut_ptr().cast::<c_void>(),
                &mut sid_len,
            )
        };
        (created != 0).then_some(sid_buf)
    }

    fn is_impersonated_member_of(token: *mut c_void, well_known_sid: u32) -> bool {
        let Some(sid_buf) = create_well_known_sid(well_known_sid) else {
            return false;
        };
        let mut is_member: i32 = 0;
        // SAFETY: `token` is a valid impersonation token opened with `OpenAsSelf = TRUE`
        // and `TOKEN_QUERY`; passing it explicitly works at SecurityIdentification level
        // (whereas NULL internally calls OpenThreadToken(..., OpenAsSelf = FALSE) and fails
        // with ERROR_BAD_IMPERSONATION_LEVEL on SecurityIdentification tokens).
        let checked = unsafe {
            CheckTokenMembership(token, sid_buf.as_ptr().cast::<c_void>(), &mut is_member)
        };
        checked != 0 && is_member != 0
    }

    fn next_fallback_conn_id() -> u64 {
        use std::sync::atomic::AtomicU64;
        static NEXT_CONN_ID: AtomicU64 = AtomicU64::new(1);
        NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed)
    }

    #[repr(C)]
    struct SidAndAttributes {
        sid: *mut c_void,
        attributes: u32,
    }

    struct LocalAllocWstr(*mut u16);

    impl Drop for LocalAllocWstr {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by `ConvertSidToStringSidW` and must be freed via `LocalFree`.
                unsafe {
                    LocalFree(self.0.cast::<c_void>());
                }
            }
        }
    }

    fn query_token_user_sid(token: *mut c_void) -> Option<String> {
        let mut needed: u32 = 0;
        // SAFETY: First call queries required buffer size for `TokenUser`.
        unsafe {
            GetTokenInformation(token, TOKEN_USER_CLASS, ptr::null_mut(), 0, &mut needed);
        }
        if needed == 0 || needed > 4096 {
            return None;
        }
        let words = (needed as usize).div_ceil(std::mem::size_of::<usize>());
        let mut buf = vec![0usize; words];
        let mut ret_len: u32 = 0;
        // SAFETY: `buf` is pointer-aligned and at least `needed` bytes long.
        let ok = unsafe {
            GetTokenInformation(
                token,
                TOKEN_USER_CLASS,
                buf.as_mut_ptr().cast::<c_void>(),
                needed,
                &mut ret_len,
            )
        };
        if ok == 0 || (ret_len as usize) < std::mem::size_of::<SidAndAttributes>() {
            return None;
        }
        // SAFETY: `TokenUser` starts with `SID_AND_ATTRIBUTES`.
        let user = unsafe { &*(buf.as_ptr().cast::<SidAndAttributes>()) };
        if user.sid.is_null() {
            return None;
        }
        let mut raw_wstr: *mut u16 = ptr::null_mut();
        // SAFETY: `user.sid` points into `buf` which stays alive for this call.
        if unsafe { ConvertSidToStringSidW(user.sid, &mut raw_wstr) } == 0 || raw_wstr.is_null() {
            return None;
        }
        let guard = LocalAllocWstr(raw_wstr);
        let mut len = 0usize;
        // SAFETY: `ConvertSidToStringSidW` returns a NUL-terminated UTF-16 string.
        unsafe {
            while len < 256 && *guard.0.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(guard.0, len);
            String::from_utf16(slice).ok()
        }
    }

    fn token_user_matches_sid(token: *mut c_void, target_sid: *const c_void) -> bool {
        let mut needed: u32 = 0;
        // SAFETY: First call queries required buffer size for `TokenUser`.
        unsafe {
            GetTokenInformation(token, TOKEN_USER_CLASS, ptr::null_mut(), 0, &mut needed);
        }
        if needed == 0 || needed > 4096 {
            return false;
        }
        let words = (needed as usize).div_ceil(std::mem::size_of::<usize>());
        let mut buf = vec![0usize; words];
        let mut ret_len: u32 = 0;
        // SAFETY: `buf` is pointer-aligned and at least `needed` bytes long.
        let ok = unsafe {
            GetTokenInformation(
                token,
                TOKEN_USER_CLASS,
                buf.as_mut_ptr().cast::<c_void>(),
                needed,
                &mut ret_len,
            )
        };
        if ok == 0 || (ret_len as usize) < std::mem::size_of::<SidAndAttributes>() {
            return false;
        }
        // SAFETY: `TokenUser` starts with `SID_AND_ATTRIBUTES`.
        let user = unsafe { &*(buf.as_ptr().cast::<SidAndAttributes>()) };
        if user.sid.is_null() {
            return false;
        }
        // SAFETY: `user.sid` points into `buf` and `target_sid` is a valid well-known SID.
        unsafe { EqualSid(user.sid, target_sid) != 0 }
    }

    fn token_groups_has_enabled_sid(token: *mut c_void, target_sid: *const c_void) -> bool {
        let mut needed: u32 = 0;
        // SAFETY: First call queries required buffer size for `TokenGroups`.
        unsafe {
            GetTokenInformation(token, TOKEN_GROUPS_CLASS, ptr::null_mut(), 0, &mut needed);
        }
        if needed == 0 || needed > 65_536 {
            return false;
        }
        let words = (needed as usize).div_ceil(std::mem::size_of::<usize>());
        let mut buf = vec![0usize; words];
        let mut ret_len: u32 = 0;
        // SAFETY: `buf` is pointer-aligned and at least `needed` bytes long.
        let ok = unsafe {
            GetTokenInformation(
                token,
                TOKEN_GROUPS_CLASS,
                buf.as_mut_ptr().cast::<c_void>(),
                needed,
                &mut ret_len,
            )
        };
        if ok == 0 || (ret_len as usize) < std::mem::size_of::<u32>() {
            return false;
        }
        // SAFETY: `TokenGroups` starts with `DWORD GroupCount`.
        let group_count = unsafe { *(buf.as_ptr().cast::<u32>()) } as usize;
        if group_count == 0 {
            return false;
        }
        let groups_offset =
            std::mem::align_of::<SidAndAttributes>().max(std::mem::size_of::<u32>());
        let Some(groups_bytes) = group_count.checked_mul(std::mem::size_of::<SidAndAttributes>())
        else {
            return false;
        };
        let Some(required_len) = groups_offset.checked_add(groups_bytes) else {
            return false;
        };
        if (ret_len as usize) < required_len {
            return false;
        }
        // SAFETY: `buf` is pointer-aligned and contains `group_count` `SID_AND_ATTRIBUTES`
        // entries starting at `groups_offset`, verified against `ret_len`.
        let groups = unsafe {
            std::slice::from_raw_parts(
                buf.as_ptr()
                    .cast::<u8>()
                    .add(groups_offset)
                    .cast::<SidAndAttributes>(),
                group_count,
            )
        };
        groups.iter().any(|group| {
            let enabled = (group.attributes & SE_GROUP_ENABLED) != 0
                && (group.attributes & SE_GROUP_USE_FOR_DENY_ONLY) == 0;
            // SAFETY: `group.sid` was checked non-null in the token groups buffer and `target_sid` is a valid SID pointer.
            enabled && !group.sid.is_null() && unsafe { EqualSid(group.sid, target_sid) != 0 }
        })
    }

    fn query_token_integrity_rid(token: *mut c_void) -> Result<u32, NamedPipeError> {
        let mut needed: u32 = 0;
        // SAFETY: First call queries required buffer size for `TokenIntegrityLevel`.
        unsafe {
            GetTokenInformation(
                token,
                TOKEN_INTEGRITY_LEVEL_CLASS,
                ptr::null_mut(),
                0,
                &mut needed,
            );
        }
        if needed == 0 || needed > 4096 {
            // SAFETY: `GetLastError` reads the calling thread's Win32 last-error code with no pointer invariants.
            let err = unsafe { GetLastError() };
            return Err(NamedPipeError::Io(format!(
                "GetTokenInformation(TokenIntegrityLevel) size query failed (Win32 error {err})"
            )));
        }
        let words = (needed as usize).div_ceil(std::mem::size_of::<usize>());
        let mut buf = vec![0usize; words];
        let mut ret_len: u32 = 0;
        // SAFETY: `buf` is pointer-aligned and at least `needed` bytes long.
        let ok = unsafe {
            GetTokenInformation(
                token,
                TOKEN_INTEGRITY_LEVEL_CLASS,
                buf.as_mut_ptr().cast::<c_void>(),
                needed,
                &mut ret_len,
            )
        };
        if ok == 0 || (ret_len as usize) < std::mem::size_of::<SidAndAttributes>() {
            // SAFETY: `GetLastError` reads the calling thread's Win32 last-error code with no pointer invariants.
            let err = unsafe { GetLastError() };
            return Err(NamedPipeError::Io(format!(
                "GetTokenInformation(TokenIntegrityLevel) failed (Win32 error {err})"
            )));
        }
        // SAFETY: `TOKEN_MANDATORY_LABEL` starts with `SID_AND_ATTRIBUTES`.
        let label = unsafe { &*(buf.as_ptr().cast::<SidAndAttributes>()) };
        // SAFETY: `label.sid` is checked non-null and points into the live `buf` filled by `GetTokenInformation`.
        let sid_valid = !label.sid.is_null() && unsafe { IsValidSid(label.sid) } != 0;
        if !sid_valid {
            return Err(NamedPipeError::Io(
                "TokenIntegrityLevel returned an invalid SID".to_string(),
            ));
        }
        // SAFETY: `label.sid` is a valid SID pointing into `buf`.
        let count_ptr = unsafe { GetSidSubAuthorityCount(label.sid) };
        if count_ptr.is_null() {
            return Err(NamedPipeError::Io(
                "GetSidSubAuthorityCount returned null for integrity SID".to_string(),
            ));
        }
        // SAFETY: `count_ptr` is a valid non-null pointer into the SID header.
        let count = unsafe { *count_ptr };
        if count == 0 {
            return Err(NamedPipeError::Io(
                "integrity SID has zero sub-authorities".to_string(),
            ));
        }
        // SAFETY: `count - 1` is in-bounds for the SID sub-authority array.
        let rid_ptr = unsafe { GetSidSubAuthority(label.sid, u32::from(count - 1)) };
        if rid_ptr.is_null() {
            return Err(NamedPipeError::Io(
                "GetSidSubAuthority returned null for integrity SID".to_string(),
            ));
        }
        // SAFETY: `rid_ptr` is a valid non-null pointer into the SID sub-authority array.
        Ok(unsafe { *rid_ptr })
    }

    fn query_token_session_id(token: *mut c_void) -> Result<u32, NamedPipeError> {
        let mut session_id: u32 = 0;
        let mut ret_len: u32 = 0;
        // SAFETY: `session_id` and `ret_len` are valid stack locals for `TokenSessionId`.
        let ok = unsafe {
            GetTokenInformation(
                token,
                TOKEN_SESSION_ID_CLASS,
                (&mut session_id as *mut u32).cast::<c_void>(),
                u32::try_from(std::mem::size_of::<u32>()).unwrap_or(4),
                &mut ret_len,
            )
        };
        if ok == 0 || ret_len != u32::try_from(std::mem::size_of::<u32>()).unwrap_or(4) {
            // SAFETY: `GetLastError` reads the calling thread's Win32 last-error code with no pointer invariants.
            let err = unsafe { GetLastError() };
            return Err(NamedPipeError::Io(format!(
                "GetTokenInformation(TokenSessionId) failed (Win32 error {err})"
            )));
        }
        Ok(session_id)
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Luid {
        low_part: u32,
        high_part: i32,
    }

    #[allow(dead_code)]
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct TokenStatistics {
        token_id: Luid,
        authentication_id: Luid,
        expiration_time: i64,
        token_type: u32,
        impersonation_level: u32,
        dynamic_charged: u32,
        dynamic_available: u32,
        group_count: u32,
        privilege_count: u32,
        modified_id: Luid,
    }

    fn query_token_logon_id(token: *mut c_void) -> Result<u64, NamedPipeError> {
        let mut stats = TokenStatistics::default();
        let mut ret_len: u32 = 0;
        // SAFETY: `stats` and `ret_len` are valid stack locals sized for `TokenStatistics`.
        let ok = unsafe {
            GetTokenInformation(
                token,
                TOKEN_STATISTICS_CLASS,
                (&mut stats as *mut TokenStatistics).cast::<c_void>(),
                u32::try_from(std::mem::size_of::<TokenStatistics>()).unwrap_or(u32::MAX),
                &mut ret_len,
            )
        };
        if ok == 0 || (ret_len as usize) < std::mem::size_of::<TokenStatistics>() {
            // SAFETY: `GetLastError` reads the calling thread's Win32 last-error code with no pointer invariants.
            let err = unsafe { GetLastError() };
            return Err(NamedPipeError::Io(format!(
                "GetTokenInformation(TokenStatistics) failed (Win32 error {err})"
            )));
        }
        let luid = stats.authentication_id;
        Ok((u64::from(luid.high_part.cast_unsigned()) << 32) | u64::from(luid.low_part))
    }

    fn pre_read_inspect_privileged_identity(
        handle: *mut c_void,
        conn_id: u64,
    ) -> Option<CallerIdentity> {
        let mut pid: u32 = 0;
        // SAFETY: `handle` is an active connected named pipe handle and `pid` is valid.
        if unsafe { GetNamedPipeClientProcessId(handle, &mut pid) } == 0 || pid == 0 {
            return None;
        }
        // SAFETY: Opening the client process with minimal query rights for pre-read slot reservation.
        let proc_handle =
            Win32Handle::new(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) })?;

        let mut raw_token: *mut c_void = ptr::null_mut();
        // SAFETY: `proc_handle` is a valid process handle and `raw_token` is a valid out-pointer.
        if unsafe { OpenProcessToken(proc_handle.as_raw(), TOKEN_QUERY, &mut raw_token) } == 0 {
            return None;
        }
        let token = Win32Handle::new(raw_token)?;

        let integrity_rid = query_token_integrity_rid(token.as_raw()).ok()?;
        if integrity_rid < SECURITY_MANDATORY_HIGH_RID {
            return None;
        }

        let sy_sid = create_well_known_sid(WIN_LOCAL_SYSTEM_SID)?;
        let sy_ptr = sy_sid.as_ptr().cast::<c_void>();
        let is_system = token_user_matches_sid(token.as_raw(), sy_ptr)
            || token_groups_has_enabled_sid(token.as_raw(), sy_ptr);

        let is_admin = if is_system {
            false
        } else if let Some(ba_sid) = create_well_known_sid(WIN_BUILTIN_ADMINISTRATORS_SID) {
            let ba_ptr = ba_sid.as_ptr().cast::<c_void>();
            token_user_matches_sid(token.as_raw(), ba_ptr)
                || token_groups_has_enabled_sid(token.as_raw(), ba_ptr)
        } else {
            false
        };

        if !is_system && !is_admin {
            return None;
        }

        let user_sid = query_token_user_sid(token.as_raw());
        let role = if is_system { "SY" } else { "BA" };
        Some(CallerIdentity::privileged(pipe_client_principal(
            handle,
            role,
            user_sid.as_deref(),
            conn_id,
        )))
    }

    /// Formats the transport principal key for a connected named-pipe client.
    ///
    /// When `query_token_user_sid` returns `None`, this emits `"{role}:pid:..."` or
    /// `"{role}:conn:..."` without a `:sid:` segment, which intentionally fails closed in
    /// `CallerPrincipal::is_privileged_admin()`.
    fn pipe_client_principal(
        handle: *mut c_void,
        role: &str,
        user_sid: Option<&str>,
        conn_id: u64,
    ) -> String {
        let mut pid: u32 = 0;
        // SAFETY: `handle` is an active connected named pipe handle and `pid` is valid.
        let has_pid = unsafe { GetNamedPipeClientProcessId(handle, &mut pid) } != 0 && pid != 0;
        match (user_sid, has_pid) {
            (Some(sid), true) => format!("{role}:sid:{sid}:pid:{pid}:conn:{conn_id}"),
            (Some(sid), false) => format!("{role}:sid:{sid}:conn:{conn_id}"),
            (None, true) => format!("{role}:pid:{pid}:conn:{conn_id}"),
            (None, false) => format!("{role}:conn:{conn_id}"),
        }
    }

    struct ImpersonationGuard;

    impl Drop for ImpersonationGuard {
        fn drop(&mut self) {
            // SAFETY: Always revert impersonation before returning to daemon context;
            // abort immediately if reverting fails so the service never runs under a client token.
            if unsafe { RevertToSelf() } == 0 {
                std::process::abort();
            }
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct VerifiedPipeClient {
        identity: CallerIdentity,
        integrity_rid: u32,
        session_id: u32,
        logon_id: u64,
    }

    fn inspect_pipe_client_identity(
        handle: *mut c_void,
        conn_id: u64,
    ) -> Result<VerifiedPipeClient, NamedPipeError> {
        // SAFETY: `handle` is an active connected named pipe handle.
        if unsafe { ImpersonateNamedPipeClient(handle) } == 0 {
            // SAFETY: `GetLastError` reads the calling thread's Win32 last-error code with no pointer invariants.
            let err = unsafe { GetLastError() };
            return Err(NamedPipeError::Io(format!(
                "ImpersonateNamedPipeClient failed (Win32 error {err})"
            )));
        }
        let _revert_guard = ImpersonationGuard;

        let mut raw_token: *mut c_void = ptr::null_mut();
        // SAFETY: Querying the current thread's impersonation token opened as self.
        if unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut raw_token) } == 0 {
            // SAFETY: `GetLastError` reads the calling thread's Win32 last-error code with no pointer invariants.
            let err = unsafe { GetLastError() };
            return Err(NamedPipeError::Io(format!(
                "OpenThreadToken failed (Win32 error {err})"
            )));
        }
        let Some(token) = Win32Handle::new(raw_token) else {
            return Err(NamedPipeError::Io(
                "OpenThreadToken returned an invalid handle".to_string(),
            ));
        };

        let mut imp_level: u32 = 0;
        let mut ret_len: u32 = 0;
        // SAFETY: `imp_level` and `ret_len` are valid stack locals for TokenImpersonationLevel.
        let ok = unsafe {
            GetTokenInformation(
                token.as_raw(),
                TOKEN_IMPERSONATION_LEVEL_CLASS,
                (&mut imp_level as *mut u32).cast::<c_void>(),
                u32::try_from(std::mem::size_of::<u32>()).unwrap_or(4),
                &mut ret_len,
            )
        };
        if ok == 0 || ret_len != u32::try_from(std::mem::size_of::<u32>()).unwrap_or(4) {
            // SAFETY: `GetLastError` reads the calling thread's Win32 last-error code with no pointer invariants.
            let err = unsafe { GetLastError() };
            return Err(NamedPipeError::Io(format!(
                "GetTokenInformation(TokenImpersonationLevel) failed (Win32 error {err})"
            )));
        }
        if imp_level < SECURITY_IDENTIFICATION {
            return Err(NamedPipeError::Io(format!(
                "client impersonation level {imp_level} is below SecurityIdentification"
            )));
        }

        let integrity_rid = query_token_integrity_rid(token.as_raw())?;
        let session_id = query_token_session_id(token.as_raw())?;
        let logon_id = query_token_logon_id(token.as_raw())?;
        // SAFETY: `WTSGetActiveConsoleSessionId` takes no parameters and returns the active console session ID.
        let active_console_session_id = unsafe { WTSGetActiveConsoleSessionId() };

        let is_system = is_impersonated_member_of(token.as_raw(), WIN_LOCAL_SYSTEM_SID);
        let is_admin =
            !is_system && is_impersonated_member_of(token.as_raw(), WIN_BUILTIN_ADMINISTRATORS_SID);
        let is_interactive = is_impersonated_member_of(token.as_raw(), WIN_INTERACTIVE_SID);
        let user_sid = query_token_user_sid(token.as_raw());

        drop(token);
        drop(_revert_guard);

        let identity = build_windows_caller_identity(
            |role| pipe_client_principal(handle, role, user_sid.as_deref(), conn_id),
            is_system,
            is_admin,
            is_interactive,
            integrity_rid,
            session_id,
            active_console_session_id,
            logon_id,
        )?;
        Ok(VerifiedPipeClient {
            identity,
            integrity_rid,
            session_id,
            logon_id,
        })
    }

    fn read_message_frame(
        handle: *mut c_void,
        max_bytes: usize,
        overlapped: bool,
        shutdown_event: Option<*mut c_void>,
        timeout_ms: u32,
        clock: &dyn crate::clock::MonotonicClock,
    ) -> Result<Option<String>, NamedPipeError> {
        let io_event = if overlapped {
            Some(create_manual_reset_event()?)
        } else {
            None
        };
        let deadline = if overlapped {
            Some(
                clock
                    .now()
                    .checked_add(Duration::from_millis(u64::from(timeout_ms)))
                    .ok_or(NamedPipeError::Disconnected)?,
            )
        } else {
            None
        };
        let max_wire_bytes = max_bytes.saturating_add(2);
        let mut message = Vec::new();
        let mut chunk = [0u8; 4096];

        loop {
            if let Some(dl) = deadline {
                if clock.now() >= dl {
                    return Err(NamedPipeError::Disconnected);
                }
            }
            let mut bytes_read: u32 = 0;
            let mut more_data = false;
            let ev_raw = io_event
                .as_ref()
                .map(|e| e.as_raw())
                .unwrap_or(ptr::null_mut());
            if let Some(ref ev) = io_event {
                // SAFETY: `ev` / `io_event` is a valid Win32 event handle owned by this scope.
                unsafe {
                    ResetEvent(ev.as_raw());
                }
            }
            let mut ov = Overlapped::with_event(ev_raw);
            let ov_raw: *mut Overlapped = &mut ov;
            let (read_out_ptr, ov_ptr) = if overlapped {
                (ptr::null_mut(), ov_raw.cast::<c_void>())
            } else {
                (&mut bytes_read as *mut u32, ptr::null_mut())
            };
            // SAFETY: `handle` is an open pipe handle, `chunk` is valid for writes up to its length, and `ov_raw` (when non-null) points to a live `Overlapped` drained before drop.
            let ok = unsafe {
                ReadFile(
                    handle,
                    chunk.as_mut_ptr().cast::<c_void>(),
                    u32::try_from(chunk.len()).unwrap_or(u32::MAX),
                    read_out_ptr,
                    ov_ptr,
                )
            };
            if ok != 0 {
                if overlapped {
                    // SAFETY: `handle` is an open overlapped pipe handle, `ov_raw` points to a live `Overlapped` struct, and the byte-count out-pointer is valid.
                    let got = unsafe { GetOverlappedResult(handle, ov_raw, &mut bytes_read, 0) };
                    if got == 0 {
                        // SAFETY: `GetLastError` reads the calling thread's Win32 last-error code with no pointer invariants.
                        let err = unsafe { GetLastError() };
                        if err == ERROR_MORE_DATA {
                            more_data = true;
                        } else {
                            return Err(NamedPipeError::Io(format!(
                                "GetOverlappedResult after synchronous ReadFile failed (Win32 error {err})"
                            )));
                        }
                    }
                }
            } else {
                // SAFETY: `GetLastError` reads the calling thread's Win32 last-error code with no pointer invariants.
                let err = unsafe { GetLastError() };
                if err == ERROR_MORE_DATA {
                    if overlapped {
                        // SAFETY: `handle` is an open overlapped pipe handle, `ov_raw` points to a live `Overlapped` struct, and the byte-count out-pointer is valid.
                        let ok = unsafe { GetOverlappedResult(handle, ov_raw, &mut bytes_read, 1) };
                        if ok == 0 {
                            // SAFETY: `GetLastError` reads the calling thread's Win32 last-error code with no pointer invariants.
                            let ov_err = unsafe { GetLastError() };
                            if ov_err != ERROR_MORE_DATA {
                                return Err(NamedPipeError::Io(format!(
                                    "GetOverlappedResult after ERROR_MORE_DATA failed (Win32 error {ov_err})"
                                )));
                            }
                        }
                    }
                    if bytes_read == 0 {
                        return Err(NamedPipeError::Io(
                            "ReadFile returned ERROR_MORE_DATA with zero bytes read".to_string(),
                        ));
                    }
                    more_data = true;
                } else if overlapped && err == ERROR_IO_PENDING {
                    let rem_ms = match deadline {
                        Some(dl) => {
                            let rem_dur = dl.saturating_duration_since(clock.now());
                            if rem_dur.is_zero() {
                                // SAFETY: `handle` is an open overlapped pipe handle and `ov` points to a live `Overlapped` struct; blocking `GetOverlappedResult(..., 1)` drains pending I/O before returning.
                                unsafe {
                                    CancelIoEx(handle, ov_raw);
                                    let mut transferred: u32 = 0;
                                    let _ =
                                        GetOverlappedResult(handle, ov_raw, &mut transferred, 1);
                                }
                                return Err(NamedPipeError::Disconnected);
                            }
                            u32::try_from(
                                rem_dur
                                    .as_millis()
                                    .clamp(1, u128::from(INFINITE_WAIT_MS - 1)),
                            )
                            .unwrap_or(INFINITE_WAIT_MS - 1)
                        }
                        None => timeout_ms.min(INFINITE_WAIT_MS - 1),
                    };
                    match wait_overlapped_io(handle, ov_raw, ev_raw, shutdown_event, rem_ms) {
                        OverlappedWait::Completed(n) => bytes_read = n,
                        OverlappedWait::MoreData(n) => {
                            bytes_read = n;
                            more_data = true;
                        }
                        OverlappedWait::Shutdown => return Ok(None),
                        OverlappedWait::TimedOut => return Err(NamedPipeError::Disconnected),
                        OverlappedWait::Disconnected => {
                            if message.is_empty() {
                                return Ok(None);
                            }
                            return Err(NamedPipeError::Disconnected);
                        }
                        OverlappedWait::Error(e) => {
                            return Err(NamedPipeError::Io(format!(
                                "ReadFile overlapped failed (Win32 error {e})"
                            )));
                        }
                    }
                } else if err == ERROR_BROKEN_PIPE || err == ERROR_NO_DATA {
                    if message.is_empty() {
                        return Ok(None);
                    }
                    return Err(NamedPipeError::Disconnected);
                } else {
                    return Err(NamedPipeError::Io(format!(
                        "ReadFile failed (Win32 error {err})"
                    )));
                }
            }

            if more_data && bytes_read == 0 {
                return Err(NamedPipeError::Io(
                    "ReadFile returned ERROR_MORE_DATA with zero bytes read".to_string(),
                ));
            }
            if bytes_read > 0 {
                message.extend_from_slice(&chunk[..bytes_read as usize]);
                if message.len() > max_wire_bytes {
                    return Err(NamedPipeError::FrameTooLarge {
                        actual: message.len(),
                        max: max_bytes,
                    });
                }
            }

            if !more_data {
                if message.is_empty() {
                    return Ok(None);
                }
                return parse_single_message_frame(&message, max_bytes).map(Some);
            }
        }
    }

    fn write_all_and_flush(
        handle: *mut c_void,
        frame: &str,
        overlapped: bool,
        shutdown_event: Option<*mut c_void>,
        timeout_ms: u32,
        clock: &dyn crate::clock::MonotonicClock,
    ) -> Result<(), NamedPipeError> {
        let bytes = frame.as_bytes();
        let mut offset = 0usize;
        let io_event = if overlapped {
            Some(create_manual_reset_event()?)
        } else {
            None
        };
        let deadline = if overlapped {
            Some(
                clock
                    .now()
                    .checked_add(Duration::from_millis(u64::from(timeout_ms)))
                    .ok_or(NamedPipeError::Disconnected)?,
            )
        } else {
            None
        };
        while offset < bytes.len() {
            if let Some(dl) = deadline {
                if clock.now() >= dl {
                    return Err(NamedPipeError::Disconnected);
                }
            }
            let remaining = &bytes[offset..];
            let to_write = u32::try_from(remaining.len()).unwrap_or(u32::MAX);
            let mut written: u32 = 0;
            let ev_raw = io_event
                .as_ref()
                .map(|e| e.as_raw())
                .unwrap_or(ptr::null_mut());
            if let Some(ref ev) = io_event {
                // SAFETY: `ev` / `io_event` is a valid Win32 event handle owned by this scope.
                unsafe {
                    ResetEvent(ev.as_raw());
                }
            }
            let mut ov = Overlapped::with_event(ev_raw);
            let ov_raw: *mut Overlapped = &mut ov;
            let (written_out_ptr, ov_ptr) = if overlapped {
                (ptr::null_mut(), ov_raw.cast::<c_void>())
            } else {
                (&mut written as *mut u32, ptr::null_mut())
            };
            // SAFETY: `handle` is an open pipe handle, `remaining` is valid for reads up to its length, and `ov_raw` (when non-null) points to a live `Overlapped` drained before drop.
            let ok = unsafe {
                WriteFile(
                    handle,
                    remaining.as_ptr().cast::<c_void>(),
                    to_write,
                    written_out_ptr,
                    ov_ptr,
                )
            };
            if ok != 0 {
                if overlapped {
                    // SAFETY: `handle` is an open overlapped pipe handle, `ov_raw` points to a live `Overlapped` struct, and the byte-count out-pointer is valid.
                    let got = unsafe { GetOverlappedResult(handle, ov_raw, &mut written, 0) };
                    if got == 0 {
                        // SAFETY: `GetLastError` reads the calling thread's Win32 last-error code with no pointer invariants.
                        let err = unsafe { GetLastError() };
                        return Err(NamedPipeError::Io(format!(
                            "GetOverlappedResult after synchronous WriteFile failed (Win32 error {err})"
                        )));
                    }
                }
            } else {
                // SAFETY: `GetLastError` reads the calling thread's Win32 last-error code with no pointer invariants.
                let err = unsafe { GetLastError() };
                if overlapped && err == ERROR_IO_PENDING {
                    let rem_ms = match deadline {
                        Some(dl) => {
                            let rem_dur = dl.saturating_duration_since(clock.now());
                            if rem_dur.is_zero() {
                                // SAFETY: `handle` is an open overlapped pipe handle and `ov` points to a live `Overlapped` struct; blocking `GetOverlappedResult(..., 1)` drains pending I/O before returning.
                                unsafe {
                                    CancelIoEx(handle, ov_raw);
                                    let mut transferred: u32 = 0;
                                    let _ =
                                        GetOverlappedResult(handle, ov_raw, &mut transferred, 1);
                                }
                                return Err(NamedPipeError::Disconnected);
                            }
                            u32::try_from(
                                rem_dur
                                    .as_millis()
                                    .clamp(1, u128::from(INFINITE_WAIT_MS - 1)),
                            )
                            .unwrap_or(INFINITE_WAIT_MS - 1)
                        }
                        None => timeout_ms.min(INFINITE_WAIT_MS - 1),
                    };
                    match wait_overlapped_io(handle, ov_raw, ev_raw, shutdown_event, rem_ms) {
                        OverlappedWait::Completed(n) | OverlappedWait::MoreData(n) => written = n,
                        OverlappedWait::Shutdown
                        | OverlappedWait::TimedOut
                        | OverlappedWait::Disconnected => {
                            return Err(NamedPipeError::Disconnected);
                        }
                        OverlappedWait::Error(e) => {
                            return Err(NamedPipeError::Io(format!(
                                "WriteFile overlapped failed (Win32 error {e})"
                            )));
                        }
                    }
                } else if err == ERROR_BROKEN_PIPE || err == ERROR_NO_DATA {
                    return Err(NamedPipeError::Disconnected);
                } else {
                    return Err(NamedPipeError::Io(format!(
                        "WriteFile failed (Win32 error {err})"
                    )));
                }
            }
            if written == 0 {
                return Err(NamedPipeError::Disconnected);
            }
            offset += written as usize;
        }
        Ok(())
    }

    /// Connected Win32 Named Pipe server instance with automatic disconnect and handle cleanup.
    pub struct Win32NamedPipeConnection {
        handle: Win32Handle,
        shutdown_event: Arc<Win32Handle>,
        conn_id: u64,
        verified_client: Mutex<Option<VerifiedPipeClient>>,
        io_timeout_ms: u32,
    }

    impl std::fmt::Debug for Win32NamedPipeConnection {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("Win32NamedPipeConnection")
                .field("conn_id", &self.conn_id)
                .field("io_timeout_ms", &self.io_timeout_ms)
                .finish()
        }
    }

    impl Drop for Win32NamedPipeConnection {
        fn drop(&mut self) {
            // SAFETY: `handle` is a valid, open server named-pipe handle.
            unsafe {
                DisconnectNamedPipe(self.handle.as_raw());
            }
        }
    }

    impl NamedPipeConnection for Win32NamedPipeConnection {
        fn caller_identity(&self) -> Result<CallerIdentity, NamedPipeError> {
            let verified = self
                .verified_client
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(ref client) = *verified {
                return Ok(client.identity.clone());
            }
            drop(verified);
            let current = inspect_pipe_client_identity(self.handle.as_raw(), self.conn_id)?;
            let mut verified = self
                .verified_client
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(ref expected) = *verified {
                if *expected != current {
                    return Err(NamedPipeError::Io(
                        "pipe client identity or security context changed between frames"
                            .to_string(),
                    ));
                }
            } else {
                *verified = Some(current.clone());
            }
            Ok(current.identity)
        }

        fn pre_read_caller_identity(&self) -> Option<CallerIdentity> {
            pre_read_inspect_privileged_identity(self.handle.as_raw(), self.conn_id)
        }

        fn pre_read_client_key(&self) -> Option<String> {
            let mut pid: u32 = 0;
            // SAFETY: `self.handle` is an active connected named pipe handle and `pid` is valid.
            let ok = unsafe { GetNamedPipeClientProcessId(self.handle.as_raw(), &mut pid) };
            if ok != 0 && pid != 0 {
                Some(format!("pid:{pid}"))
            } else {
                None
            }
        }

        fn read_frame(&mut self, max_bytes: usize) -> Result<Option<String>, NamedPipeError> {
            let frame = read_message_frame(
                self.handle.as_raw(),
                max_bytes,
                true,
                Some(self.shutdown_event.as_raw()),
                self.io_timeout_ms,
                &crate::clock::RealDbusClock,
            )?;
            if frame.is_some() {
                let current = inspect_pipe_client_identity(self.handle.as_raw(), self.conn_id)?;
                let mut verified = self
                    .verified_client
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(ref expected) = *verified {
                    if *expected != current {
                        return Err(NamedPipeError::Io(
                            "pipe client identity or security context changed between frames"
                                .to_string(),
                        ));
                    }
                } else {
                    *verified = Some(current);
                }
            }
            Ok(frame)
        }

        fn write_frame(&mut self, frame: &str) -> Result<(), NamedPipeError> {
            write_all_and_flush(
                self.handle.as_raw(),
                frame,
                true,
                Some(self.shutdown_event.as_raw()),
                self.io_timeout_ms.min(SERVER_IO_TIMEOUT_MS),
                &crate::clock::RealDbusClock,
            )
        }

        fn set_io_timeout(&mut self, timeout: Duration) {
            let ms = u32::try_from(
                timeout
                    .as_millis()
                    .clamp(1, u128::from(INFINITE_WAIT_MS - 1)),
            )
            .unwrap_or(INFINITE_WAIT_MS - 1);
            self.io_timeout_ms = ms;
        }
    }

    /// Real Windows Named Pipe server transport backed by `kernel32` and `advapi32`.
    pub struct Win32NamedPipeTransport {
        pipe_path: String,
        acl_policy: PipeAclPolicy,
        first_instance: AtomicBool,
        next_handle: Mutex<Option<Win32Handle>>,
        shutdown_event: Arc<Win32Handle>,
        shutting_down: AtomicBool,
    }

    impl Win32NamedPipeTransport {
        /// Creates a new Win32 Named Pipe transport after validating `pipe_path` and `sddl`.
        pub fn new(pipe_path: impl Into<String>, sddl: &str) -> Result<Self, NamedPipeError> {
            let pipe_path = pipe_path.into();
            validate_local_pipe_path(&pipe_path)?;
            let acl_policy = PipeAclPolicy::parse_and_validate(sddl)?;
            let shutdown_event = Arc::new(create_manual_reset_event()?);
            Ok(Self {
                pipe_path,
                acl_policy,
                first_instance: AtomicBool::new(true),
                next_handle: Mutex::new(None),
                shutdown_event,
                shutting_down: AtomicBool::new(false),
            })
        }

        /// Creates a transport for [`WINDOWS_NAMED_PIPE_PATH`] with [`WINDOWS_PIPE_SDDL`].
        pub fn default_secure() -> Result<Self, NamedPipeError> {
            let shutdown_event = Arc::new(create_manual_reset_event()?);
            Ok(Self {
                pipe_path: WINDOWS_NAMED_PIPE_PATH.to_string(),
                acl_policy: PipeAclPolicy::default_policy(),
                first_instance: AtomicBool::new(true),
                next_handle: Mutex::new(None),
                shutdown_event,
                shutting_down: AtomicBool::new(false),
            })
        }

        fn create_pipe_instance(&self, first: bool) -> Result<Win32Handle, NamedPipeError> {
            let sd_guard = SecurityDescriptorGuard::from_sddl(self.acl_policy.sddl())?;
            let sa = SecurityAttributes {
                n_length: u32::try_from(std::mem::size_of::<SecurityAttributes>()).unwrap_or(0),
                lp_security_descriptor: sd_guard.as_ptr(),
                b_inherit_handle: 0,
            };

            let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
            if first {
                open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
            }
            let pipe_mode =
                PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
            let wide_name = encode_wide(&self.pipe_path);
            let buf_size = u32::try_from(MAX_IPC_FRAME_BYTES).unwrap_or(u32::MAX);

            // SAFETY: `wide_name` is NUL-terminated UTF-16 and `sa` references a valid `SecurityAttributes` with a live security descriptor.
            let raw_handle = unsafe {
                CreateNamedPipeW(
                    wide_name.as_ptr(),
                    open_mode,
                    pipe_mode,
                    PIPE_UNLIMITED_INSTANCES,
                    buf_size,
                    buf_size,
                    0,
                    &sa,
                )
            };
            let last_err = if raw_handle.is_null() || raw_handle == invalid_handle_value() {
                // SAFETY: `GetLastError` reads the calling thread's Win32 last-error code with no pointer invariants.
                unsafe { GetLastError() }
            } else {
                0
            };
            drop(sd_guard);

            Win32Handle::new(raw_handle).ok_or_else(|| {
                NamedPipeError::Io(format!(
                    "CreateNamedPipeW failed for '{}' (Win32 error {last_err})",
                    self.pipe_path
                ))
            })
        }

        /// Pre-binds the initial Named Pipe instance with `FILE_FLAG_FIRST_PIPE_INSTANCE`
        /// before signaling readiness (e.g. `SERVICE_RUNNING`), so pipe-creation errors
        /// such as `ERROR_ACCESS_DENIED` surface early and clients never observe
        /// `ERROR_FILE_NOT_FOUND` after readiness (`R4-1`).
        ///
        /// Idempotent: returns `Ok(())` if a listening handle is already prepared.
        pub fn prepare_first_instance(&self) -> Result<(), NamedPipeError> {
            let mut slot = self.next_handle.lock().unwrap_or_else(|e| e.into_inner());
            if self.shutting_down.load(Ordering::SeqCst) {
                *slot = None;
                return Err(NamedPipeError::Shutdown);
            }
            if slot.is_some() {
                return Ok(());
            }
            let is_first = self.first_instance.load(Ordering::SeqCst);
            let created = self.create_pipe_instance(is_first)?;
            if is_first {
                self.first_instance.store(false, Ordering::SeqCst);
            }
            *slot = Some(created);
            Ok(())
        }
    }

    impl Win32NamedPipeTransport {
        fn is_shutdown_active(&self, shutdown: Option<&AtomicBool>) -> bool {
            self.shutting_down.load(Ordering::SeqCst)
                || shutdown.is_some_and(|s| s.load(Ordering::SeqCst))
        }

        fn store_next_handle(
            &self,
            next: Win32Handle,
            shutdown: Option<&AtomicBool>,
            replace_existing: bool,
        ) -> bool {
            let mut slot = self.next_handle.lock().unwrap_or_else(|e| e.into_inner());
            if self.is_shutdown_active(shutdown) {
                drop(next);
                return false;
            }
            if replace_existing || slot.is_none() {
                *slot = Some(next);
            } else {
                drop(next);
            }
            true
        }

        fn accept_inner(
            &self,
            shutdown: Option<&AtomicBool>,
        ) -> Result<Option<Win32NamedPipeConnection>, NamedPipeError> {
            if self.is_shutdown_active(shutdown) {
                self.signal_shutdown();
                return Ok(None);
            }
            let handle = {
                let mut slot = self.next_handle.lock().unwrap_or_else(|e| e.into_inner());
                if self.is_shutdown_active(shutdown) {
                    *slot = None;
                    return Ok(None);
                }
                if let Some(existing) = slot.take() {
                    existing
                } else {
                    let is_first = self.first_instance.load(Ordering::SeqCst);
                    let created = self.create_pipe_instance(is_first)?;
                    if is_first {
                        self.first_instance.store(false, Ordering::SeqCst);
                    }
                    created
                }
            };

            let io_event = create_manual_reset_event()?;
            let poll_ms = if shutdown.is_some() {
                ACCEPT_POLL_INTERVAL_MS
            } else {
                INFINITE_WAIT_MS
            };
            loop {
                if self.is_shutdown_active(shutdown) {
                    self.signal_shutdown();
                    return Ok(None);
                }
                // SAFETY: `ev` / `io_event` is a valid Win32 event handle owned by this scope.
                unsafe {
                    ResetEvent(io_event.as_raw());
                }
                let mut ov = Overlapped::with_event(io_event.as_raw());
                let ov_raw: *mut Overlapped = &mut ov;
                let connected =
                    // SAFETY: `handle` is a valid overlapped server named-pipe handle and `ov_raw` points to a live `Overlapped` struct drained before drop.
                    unsafe { ConnectNamedPipe(handle.as_raw(), ov_raw.cast::<c_void>()) };
                if connected != 0 {
                    break;
                }
                // SAFETY: `GetLastError` reads the calling thread's Win32 last-error code with no pointer invariants.
                let err = unsafe { GetLastError() };
                if err == ERROR_PIPE_CONNECTED {
                    break;
                }
                if err == ERROR_IO_PENDING {
                    match wait_overlapped_accept(
                        handle.as_raw(),
                        ov_raw,
                        io_event.as_raw(),
                        self.shutdown_event.as_raw(),
                        shutdown,
                        poll_ms,
                    ) {
                        OverlappedWait::Completed(_) | OverlappedWait::MoreData(_) => break,
                        OverlappedWait::Shutdown => {
                            if self.is_shutdown_active(shutdown) {
                                self.signal_shutdown();
                            }
                            return Ok(None);
                        }
                        OverlappedWait::Disconnected => {
                            // SAFETY: `handle` is a valid, open server named-pipe handle.
                            unsafe {
                                DisconnectNamedPipe(handle.as_raw());
                            }
                            continue;
                        }
                        OverlappedWait::TimedOut => continue,
                        OverlappedWait::Error(e) => {
                            if !self.is_shutdown_active(shutdown) {
                                if let Ok(replacement) = self.create_pipe_instance(false) {
                                    let _ = self.store_next_handle(replacement, shutdown, false);
                                }
                            }
                            return Err(NamedPipeError::Io(format!(
                                "ConnectNamedPipe overlapped failed (Win32 error {e})"
                            )));
                        }
                    }
                }
                if err == ERROR_NO_DATA || err == ERROR_BROKEN_PIPE {
                    // SAFETY: `handle` is a valid, open server named-pipe handle.
                    unsafe {
                        DisconnectNamedPipe(handle.as_raw());
                    }
                    continue;
                }
                if !self.is_shutdown_active(shutdown) {
                    if let Ok(replacement) = self.create_pipe_instance(false) {
                        let _ = self.store_next_handle(replacement, shutdown, false);
                    }
                }
                return Err(NamedPipeError::Io(format!(
                    "ConnectNamedPipe failed (Win32 error {err})"
                )));
            }

            if self.is_shutdown_active(shutdown) {
                // SAFETY: `handle` is a valid, open server named-pipe handle.
                unsafe {
                    DisconnectNamedPipe(handle.as_raw());
                }
                return Ok(None);
            }
            let next = match self.create_pipe_instance(false) {
                Ok(next) => next,
                Err(err) => {
                    // SAFETY: `handle` is a valid, open server named-pipe handle.
                    unsafe {
                        DisconnectNamedPipe(handle.as_raw());
                    }
                    return Err(err);
                }
            };
            if !self.store_next_handle(next, shutdown, true) {
                // SAFETY: `handle` is a valid, open server named-pipe handle.
                unsafe {
                    DisconnectNamedPipe(handle.as_raw());
                }
                return Ok(None);
            }

            Ok(Some(Win32NamedPipeConnection {
                handle,
                shutdown_event: Arc::clone(&self.shutdown_event),
                conn_id: next_fallback_conn_id(),
                verified_client: Mutex::new(None),
                io_timeout_ms: FIRST_FRAME_IO_TIMEOUT_MS.min(SERVER_IO_TIMEOUT_MS),
            }))
        }
    }

    impl NamedPipeTransport for Win32NamedPipeTransport {
        type Connection = Win32NamedPipeConnection;

        fn pipe_path(&self) -> &str {
            &self.pipe_path
        }

        fn acl_policy(&self) -> &PipeAclPolicy {
            &self.acl_policy
        }

        fn prepare_listener(&self) -> Result<(), NamedPipeError> {
            self.prepare_first_instance()
        }

        fn signal_shutdown(&self) {
            self.shutting_down.store(true, Ordering::SeqCst);
            // SAFETY: `self.shutdown_event` is a valid Win32 event handle owned by `self`.
            unsafe {
                SetEvent(self.shutdown_event.as_raw());
            }
            let mut slot = self.next_handle.lock().unwrap_or_else(|e| e.into_inner());
            *slot = None;
        }

        fn accept(&self) -> Result<Option<Self::Connection>, NamedPipeError> {
            self.accept_inner(None)
        }

        fn accept_with_shutdown(
            &self,
            shutdown: &AtomicBool,
        ) -> Result<Option<Self::Connection>, NamedPipeError> {
            self.accept_inner(Some(shutdown))
        }
    }

    /// Win32 Named Pipe client backed by `CreateFileW` / `ReadFile` / `WriteFile`.
    pub struct Win32NamedPipeClient {
        handle: Option<Win32Handle>,
        max_response_bytes: usize,
    }

    const FILE_TYPE_PIPE: u32 = 0x0003;
    const READ_CONTROL: u32 = 1 << 17;
    const SE_KERNEL_OBJECT: u32 = 6;
    const OWNER_SECURITY_INFORMATION: u32 = 0x0000_0001;

    /// Verifies that the connected Named Pipe server object is owned by `LOCAL SYSTEM` or
    /// `BUILTIN\Administrators`, rejecting unprivileged pipe-squatters (`W3-P2-9`).
    fn verify_pipe_server_owner(
        handle: &Win32Handle,
        pipe_path: &str,
    ) -> Result<(), NamedPipeError> {
        struct LocalSdGuard(*mut c_void);
        impl Drop for LocalSdGuard {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    // SAFETY: `self.0` was allocated by `GetSecurityInfo`.
                    unsafe {
                        let _ = LocalFree(self.0);
                    }
                }
            }
        }

        let mut owner_sid: *mut c_void = ptr::null_mut();
        let mut sd: *mut c_void = ptr::null_mut();
        // SAFETY: `handle` is an open pipe handle opened with `READ_CONTROL`.
        let status = unsafe {
            GetSecurityInfo(
                handle.as_raw(),
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner_sid,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut sd,
            )
        };
        let _sd_guard = LocalSdGuard(sd);
        if status != 0 {
            return Err(NamedPipeError::Io(format!(
                "GetSecurityInfo(OWNER) failed for '{}' (Win32 error {status})",
                pipe_path
            )));
        }
        // SAFETY: `owner_sid` points into `sd`, which stays alive for `_sd_guard`.
        if owner_sid.is_null() || unsafe { IsValidSid(owner_sid) } == 0 {
            return Err(NamedPipeError::Io(format!(
                "Invalid owner SID on Named Pipe '{}'",
                pipe_path
            )));
        }

        let matches_well_known = |sid_type: u32| -> bool {
            let mut buf = [0u32; 17];
            let mut cb = u32::try_from(std::mem::size_of_val(&buf)).unwrap_or(68);
            // SAFETY: `buf` is a 4-byte-aligned 68-byte SID buffer (`SECURITY_MAX_SID_SIZE`).
            let ok = unsafe {
                CreateWellKnownSid(sid_type, ptr::null(), buf.as_mut_ptr().cast(), &mut cb)
            };
            // SAFETY: `owner_sid` was validated by `IsValidSid` above and `buf` holds a valid SID initialized by `CreateWellKnownSid`.
            ok != 0 && unsafe { EqualSid(owner_sid, buf.as_ptr().cast()) } != 0
        };

        if !matches_well_known(WIN_LOCAL_SYSTEM_SID)
            && !matches_well_known(WIN_BUILTIN_ADMINISTRATORS_SID)
        {
            let mut server_pid = 0u32;
            // Allow same-process test pipes owned by an unprivileged CI runner while keeping
            // the production endpoint and all cross-process pipes restricted to SYSTEM/Admins.
            // SAFETY: `handle` is an open pipe handle and `server_pid` is valid writable storage.
            let is_same_process_test_pipe = !pipe_path
                .eq_ignore_ascii_case(WINDOWS_NAMED_PIPE_PATH)
                && unsafe { GetNamedPipeServerProcessId(handle.as_raw(), &mut server_pid) } != 0
                && server_pid == std::process::id();
            if !is_same_process_test_pipe {
                return Err(NamedPipeError::Io(format!(
                    "Refusing Named Pipe '{}': server owner is neither SYSTEM nor Administrators",
                    pipe_path
                )));
            }
        }
        Ok(())
    }

    impl Win32NamedPipeClient {
        /// Connects to a local Windows Named Pipe endpoint (e.g. `\\.\pipe\ucc-rusted`).
        pub fn connect(pipe_path: &str) -> Result<Self, NamedPipeError> {
            Self::connect_with_timeout(pipe_path, 2_000)
        }

        /// Connects to a local Windows Named Pipe endpoint bounded by `timeout_ms`.
        pub fn connect_with_timeout(
            pipe_path: &str,
            timeout_ms: u32,
        ) -> Result<Self, NamedPipeError> {
            use crate::clock::MonotonicClock;
            validate_local_pipe_path(pipe_path)?;
            let wide_name = encode_wide(pipe_path);
            let clock = crate::clock::RealDbusClock;
            let deadline = clock
                .now()
                .checked_add(Duration::from_millis(u64::from(timeout_ms.max(1))))
                .ok_or_else(|| {
                    NamedPipeError::Io(format!("Invalid timeout connecting to '{pipe_path}'"))
                })?;
            let mut last_err = 0u32;
            let mut attempt = 0u32;
            loop {
                if deadline.saturating_duration_since(clock.now()).is_zero() {
                    return Err(NamedPipeError::Io(format!(
                        "Timed out connecting to Named Pipe '{}' (last Win32 error {last_err})",
                        pipe_path
                    )));
                }
                // SAFETY: `wide_name` is NUL-terminated UTF-16 and all other pointer arguments are null.
                let raw_handle = unsafe {
                    CreateFileW(
                        wide_name.as_ptr(),
                        PIPE_CLIENT_ACCESS | READ_CONTROL,
                        0,
                        ptr::null(),
                        OPEN_EXISTING,
                        FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION_FLAG,
                        ptr::null_mut(),
                    )
                };
                if let Some(handle) = Win32Handle::new(raw_handle) {
                    // SAFETY: `handle` is a valid, open Win32 handle.
                    if unsafe { GetFileType(handle.as_raw()) } != FILE_TYPE_PIPE {
                        return Err(NamedPipeError::Io(format!(
                            "endpoint '{}' is not a Windows Named Pipe (FILE_TYPE_PIPE)",
                            pipe_path
                        )));
                    }
                    verify_pipe_server_owner(&handle, pipe_path)?;
                    let read_mode = PIPE_READMODE_MESSAGE;
                    // SAFETY: `handle` is a verified local pipe handle opened with FILE_WRITE_ATTRIBUTES.
                    if unsafe {
                        SetNamedPipeHandleState(
                            handle.as_raw(),
                            &read_mode,
                            ptr::null(),
                            ptr::null(),
                        )
                    } == 0
                    {
                        // SAFETY: `GetLastError` reads the calling thread's Win32 last-error code with no pointer invariants.
                        let err = unsafe { GetLastError() };
                        return Err(NamedPipeError::Io(format!(
                            "SetNamedPipeHandleState(PIPE_READMODE_MESSAGE) failed for '{}' (Win32 error {err})",
                            pipe_path
                        )));
                    }
                    return Ok(Self {
                        handle: Some(handle),
                        max_response_bytes: MAX_IPC_RESPONSE_BYTES,
                    });
                }
                // SAFETY: `GetLastError` reads the calling thread's Win32 last-error code with no pointer invariants.
                last_err = unsafe { GetLastError() };
                if last_err == ERROR_PIPE_BUSY && attempt < 4 {
                    let rem = deadline.saturating_duration_since(clock.now());
                    if rem.is_zero() {
                        return Err(NamedPipeError::Io(format!(
                            "Timed out connecting to Named Pipe '{}' (Win32 error {last_err})",
                            pipe_path
                        )));
                    }
                    let wait_ms = rem.as_millis().clamp(1, 500) as u32;
                    // SAFETY: `wide_name` is a NUL-terminated UTF-16 pipe path.
                    unsafe {
                        WaitNamedPipeW(wide_name.as_ptr(), wait_ms);
                    }
                    attempt += 1;
                    continue;
                }
                break;
            }
            Err(NamedPipeError::Io(format!(
                "CreateFileW failed for '{}' (Win32 error {last_err})",
                pipe_path
            )))
        }

        /// Sends one framed [`IpcRequest`] and reads the framed [`IpcResponse`] using
        /// the default IPC I/O timeout (`SERVER_IO_TIMEOUT_MS`).
        pub fn call(&mut self, req: &IpcRequest) -> Result<IpcResponse, NamedPipeError> {
            self.call_with_timeout(req, SERVER_IO_TIMEOUT_MS)
        }

        /// Sends one framed [`IpcRequest`] and reads the framed [`IpcResponse`] with
        /// an explicit shared overlapped I/O timeout in milliseconds.
        pub fn call_with_timeout(
            &mut self,
            req: &IpcRequest,
            timeout_ms: u32,
        ) -> Result<IpcResponse, NamedPipeError> {
            let raw_handle = self
                .handle
                .as_ref()
                .ok_or(NamedPipeError::Disconnected)?
                .as_raw();
            let clock = crate::clock::RealDbusClock;
            let timeout_ms = timeout_ms.clamp(1, INFINITE_WAIT_MS - 1);
            let deadline = clock
                .now()
                .checked_add(Duration::from_millis(u64::from(timeout_ms)))
                .ok_or_else(|| {
                    self.handle = None;
                    NamedPipeError::Disconnected
                })?;
            let wire =
                encode_frame(req).map_err(|e| NamedPipeError::InvalidFrame(e.to_string()))?;
            if let Err(err) = write_all_and_flush(raw_handle, &wire, true, None, timeout_ms, &clock)
            {
                self.handle = None;
                return Err(err);
            }
            let rem_dur = deadline.saturating_duration_since(clock.now());
            if rem_dur.is_zero() {
                self.handle = None;
                return Err(NamedPipeError::Disconnected);
            }
            let read_timeout_ms = u32::try_from(
                rem_dur
                    .as_millis()
                    .clamp(1, u128::from(INFINITE_WAIT_MS - 1)),
            )
            .unwrap_or(INFINITE_WAIT_MS - 1);
            let raw_resp = match read_message_frame(
                raw_handle,
                self.max_response_bytes,
                true,
                None,
                read_timeout_ms,
                &clock,
            ) {
                Ok(Some(raw)) => raw,
                Ok(None) => {
                    self.handle = None;
                    return Err(NamedPipeError::Disconnected);
                }
                Err(err) => {
                    self.handle = None;
                    return Err(err);
                }
            };
            let resp = match decode_frame_bounded::<IpcResponse>(&raw_resp, self.max_response_bytes)
            {
                Ok(resp) => resp,
                Err(err) => {
                    self.handle = None;
                    return Err(NamedPipeError::InvalidFrame(err.to_string()));
                }
            };
            if resp.id != req.id {
                self.handle = None;
                if resp.id == 0 && !resp.ok {
                    let reason = resp
                        .error
                        .unwrap_or_else(|| "server rejected IPC request before decode".to_string());
                    return Err(NamedPipeError::InvalidFrame(reason));
                }
                return Err(NamedPipeError::InvalidFrame(format!(
                    "mismatched IPC response id: expected {}, got {}",
                    req.id, resp.id
                )));
            }
            Ok(resp)
        }
    }
}

#[cfg(windows)]
pub use win32::{Win32NamedPipeClient, Win32NamedPipeConnection, Win32NamedPipeTransport};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::{decode_response_frame, IpcFrameError};

    struct LargeMonitorBackend {
        payload: Vec<u8>,
    }

    impl UccdBackend for LargeMonitorBackend {
        fn get_monitor_data_since(&self, _since_timestamp_ms: i64) -> Vec<u8> {
            self.payload.clone()
        }
    }

    #[test]
    fn r1_01_large_monitor_response_exceeds_request_limit_but_decodes_under_response_limit(
    ) -> Result<(), String> {
        // 100 KiB of binary monitor history expands to ~390 KiB as a JSON byte array,
        // exceeding MAX_IPC_FRAME_BYTES (256 KiB) while staying well below MAX_IPC_RESPONSE_BYTES.
        let payload = vec![123u8; 100 * 1024];
        let backend = Arc::new(LargeMonitorBackend {
            payload: payload.clone(),
        });
        let transport = MockNamedPipeTransport::default_secure();
        let req = IpcRequest {
            id: 77,
            method: "GetMonitorDataSince".to_string(),
            params: serde_json::json!({ "sinceTimestampMs": 0 }),
        };
        let encoded_req = encode_frame(&req).map_err(|e| format!("encode_frame failed: {e}"))?;
        let responses_handle =
            transport.enqueue_session(CallerIdentity::interactive("IU:alice"), vec![encoded_req]);

        let server = NamedPipeServer::new(transport, backend);
        let stats = server
            .run_until_shutdown()
            .map_err(|e| format!("server run failed: {e}"))?;
        assert_eq!(stats.requests_served, 1);
        assert_eq!(stats.rejected_frames, 0);

        let raw_responses = responses_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        assert_eq!(raw_responses.len(), 1);
        let raw_resp = &raw_responses[0];
        assert!(
            raw_resp.len() > MAX_IPC_FRAME_BYTES,
            "expected response ({} bytes) to exceed MAX_IPC_FRAME_BYTES ({MAX_IPC_FRAME_BYTES})",
            raw_resp.len()
        );
        assert!(
            raw_resp.len() < MAX_IPC_RESPONSE_BYTES,
            "expected response ({} bytes) to fit within MAX_IPC_RESPONSE_BYTES ({MAX_IPC_RESPONSE_BYTES})",
            raw_resp.len()
        );

        // Old request-sized bound rejects this response...
        assert!(matches!(
            parse_single_message_frame(raw_resp.as_bytes(), MAX_IPC_FRAME_BYTES),
            Err(NamedPipeError::FrameTooLarge { .. })
        ));
        assert!(matches!(
            decode_frame_bounded::<IpcResponse>(raw_resp, MAX_IPC_FRAME_BYTES),
            Err(IpcFrameError::Oversized { .. })
        ));

        // ...while the dedicated response ceiling parses and decodes it cleanly.
        let parsed = parse_single_message_frame(raw_resp.as_bytes(), MAX_IPC_RESPONSE_BYTES)
            .map_err(|e| format!("parse_single_message_frame failed: {e}"))?;
        let decoded = decode_response_frame(&parsed)
            .map_err(|e| format!("decode_response_frame failed: {e}"))?;
        assert!(decoded.ok);
        assert_eq!(decoded.id, 77);
        let arr_len = decoded
            .result
            .as_ref()
            .and_then(|v| v.as_array())
            .map(Vec::len);
        assert_eq!(arr_len, Some(payload.len()));
        Ok(())
    }

    #[test]
    fn r1_01_server_still_rejects_oversized_request_and_caps_oversized_response(
    ) -> Result<(), String> {
        let backend = Arc::new(crate::backend::DefaultUccdBackend::new());
        let transport = MockNamedPipeTransport::default_secure();
        let pad = "x".repeat(MAX_IPC_FRAME_BYTES + 64);
        let oversized_req = format!(
            "{{\"id\":1,\"method\":\"GetDiagnosticsJSON\",\"params\":{{\"pad\":\"{pad}\"}}}}\n"
        );
        let responses_handle =
            transport.enqueue_session(CallerIdentity::interactive("IU:bob"), vec![oversized_req]);

        let server = NamedPipeServer::new(transport, backend);
        let stats = server
            .run_until_shutdown()
            .map_err(|e| format!("server run failed: {e}"))?;
        assert_eq!(stats.requests_served, 0);
        assert_eq!(stats.rejected_frames, 1);
        let raw_responses = responses_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        assert_eq!(raw_responses.len(), 1);
        let resp = decode_response_frame(&raw_responses[0])
            .map_err(|e| format!("decode_response_frame failed: {e}"))?;
        assert!(!resp.ok);
        assert!(resp
            .error
            .as_deref()
            .is_some_and(|e| e.contains("exceeds maximum size")));

        // Verify response ceiling rejects frames strictly larger than MAX_IPC_RESPONSE_BYTES.
        let huge = "a".repeat(MAX_IPC_RESPONSE_BYTES + 1);
        assert!(matches!(
            decode_response_frame(&huge),
            Err(IpcFrameError::Oversized { max, .. }) if max == MAX_IPC_RESPONSE_BYTES
        ));
        Ok(())
    }

    #[test]
    fn r1_02_worker_permit_downgrade_from_privileged_reaccounts_or_fails_closed(
    ) -> Result<(), String> {
        let clock = default_clock();
        let shutdown = AtomicBool::new(false);
        // max_workers=4, privileged_reserved=2 => max_unprivileged=2, max_per_client=1
        let pool = Arc::new(BoundedWorkerPool::new(4, 2, 1));

        let priv_caller = CallerIdentity::privileged("BA:admin");
        let iu_alice = CallerIdentity::interactive("IU:alice");
        let iu_bob = CallerIdentity::interactive("IU:bob");

        // 1. Pre-read privileged permit downgraded to IU:alice succeeds when unprivileged quota has room,
        //    and accounts against active_unprivileged + unprivileged_by_client.
        let mut p1 = pool
            .acquire_timeout(
                Some(&priv_caller),
                None,
                Duration::from_millis(50),
                clock.as_ref(),
                &shutdown,
            )
            .ok_or_else(|| "failed to acquire privileged permit p1".to_string())?;
        assert!(p1.classify(&iu_alice).is_ok());
        assert!(matches!(p1.kind, PermitKind::Unprivileged(_)));
        {
            let st = pool.state.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(st.active_total, 1);
            assert_eq!(st.active_unprivileged, 1);
            assert_eq!(st.unprivileged_by_client.get("IU:alice").copied(), Some(1));
        }

        // 2. Second pre-read privileged permit downgraded to the same IU:alice must fail closed
        //    because max_per_unprivileged_client=1 is already exhausted for IU:alice.
        let mut p2 = pool
            .acquire_timeout(
                Some(&priv_caller),
                None,
                Duration::from_millis(50),
                clock.as_ref(),
                &shutdown,
            )
            .ok_or_else(|| "failed to acquire privileged permit p2".to_string())?;
        let err_per_client = p2.classify(&iu_alice);
        assert!(err_per_client.is_err());
        drop(p2);
        {
            let st = pool.state.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(st.active_total, 1);
            assert_eq!(st.active_unprivileged, 1);
        }

        // 3. Fill the second unprivileged slot with IU:bob.
        let p_bob = pool
            .acquire_timeout(
                Some(&iu_bob),
                None,
                Duration::from_millis(50),
                clock.as_ref(),
                &shutdown,
            )
            .ok_or_else(|| "failed to acquire unprivileged permit p_bob".to_string())?;

        // 4. Now max_unprivileged=2 is saturated. A pre-read privileged permit downgraded to IU:carol
        //    must fail closed rather than occupying a reserved privileged slot.
        let iu_carol = CallerIdentity::interactive("IU:carol");
        let mut p3 = pool
            .acquire_timeout(
                Some(&priv_caller),
                None,
                Duration::from_millis(50),
                clock.as_ref(),
                &shutdown,
            )
            .ok_or_else(|| "failed to acquire privileged permit p3".to_string())?;
        let err_pool_full = p3.classify(&iu_carol);
        assert!(err_pool_full.is_err());
        drop(p3);

        // Both reserved privileged slots remain available for genuine privileged callers.
        let p_priv1 = pool.acquire_timeout(
            Some(&priv_caller),
            None,
            Duration::from_millis(50),
            clock.as_ref(),
            &shutdown,
        );
        let p_priv2 = pool.acquire_timeout(
            Some(&priv_caller),
            None,
            Duration::from_millis(50),
            clock.as_ref(),
            &shutdown,
        );
        assert!(p_priv1.is_some());
        assert!(p_priv2.is_some());

        drop(p_priv1);
        drop(p_priv2);
        drop(p_bob);
        drop(p1);

        let st = pool.state.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(st.active_total, 0);
        assert_eq!(st.active_unprivileged, 0);
        assert_eq!(st.active_unidentified, 0);
        assert!(st.unprivileged_by_client.is_empty());
        Ok(())
    }
}
