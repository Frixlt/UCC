// SPDX-License-Identifier: GPL-3.0-or-later
//! Interactive localhost HTTP GUI server for `ucc-stand-ui` (`STAND.GUI`).
//!
//! Serves an interactive HTML5/SVG simulation console bound strictly to loopback (`127.0.0.1` / `::1`)
//! with Mode A/B fixture selection, Play/Pause/Step/Seek/Replay/Branch controls, and live
//! JSON state inspection backed by an isolated [`StandSession`].

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::gui::{build_gui_frame_model, GuiFrameModel};
use crate::session::{StandSession, StandUiError};

const MAX_HTTP_HEAD_BYTES: usize = 8 * 1024;
const MAX_HTTP_HEADERS: usize = 64;
const MAX_HTTP_BODY_BYTES: usize = 16 * 1024;
const MAX_PLAY_BURST_STEPS: usize = 64;
const SOCKET_IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Named simulation fixture presets selectable from the interactive GUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StandFixturePreset {
    /// Mode A deterministic single-actor baseline (`seed = 1`).
    ModeABaseline,
    /// Mode A deterministic thermal ramp scenario (`seed = 7`).
    ModeAThermalStress,
    /// Mode B concurrent multi-actor contention scenario (`seed = 42`).
    ModeBContention,
}

impl StandFixturePreset {
    pub const fn seed(self) -> u64 {
        match self {
            Self::ModeABaseline => 1,
            Self::ModeAThermalStress => 7,
            Self::ModeBContention => 42,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::ModeABaseline => "mode-a-baseline",
            Self::ModeAThermalStress => "mode-a-thermal-stress",
            Self::ModeBContention => "mode-b-contention",
        }
    }
}

/// Interactive GUI state payload returned by `GET /api/state` and `POST /api/action`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InteractiveGuiState {
    pub fixture: StandFixturePreset,
    pub playing: bool,
    pub model: GuiFrameModel,
}

/// Action request payload accepted by `POST /api/action`.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum GuiActionRequest {
    Step,
    Back,
    Play {
        #[serde(default = "default_play_steps")]
        steps: usize,
    },
    Pause,
    Replay,
    Seek {
        step: usize,
    },
    Branch {
        name: String,
    },
    Switch {
        name: String,
    },
    FaultClear,
    ProfileReset,
    SelectFixture {
        fixture: StandFixturePreset,
    },
}

fn default_play_steps() -> usize {
    5
}

/// Stateful controller behind the localhost interactive GUI server.
pub struct InteractiveGuiController {
    fixture: StandFixturePreset,
    playing: bool,
    session: StandSession,
}

impl InteractiveGuiController {
    pub fn new(fixture: StandFixturePreset) -> Self {
        Self {
            fixture,
            playing: false,
            session: StandSession::new(fixture.seed(), fixture.label()),
        }
    }

    pub fn from_session(session: StandSession) -> Self {
        Self {
            fixture: StandFixturePreset::ModeABaseline,
            playing: false,
            session,
        }
    }

    pub fn snapshot(&self) -> InteractiveGuiState {
        InteractiveGuiState {
            fixture: self.fixture,
            playing: self.playing,
            model: build_gui_frame_model(&self.session),
        }
    }

    /// Applies an interactive GUI action atomically (only updates `playing` after session succeeds).
    pub fn apply(&mut self, req: GuiActionRequest) -> Result<InteractiveGuiState, StandUiError> {
        match req {
            GuiActionRequest::Step => {
                self.session.step_forward()?;
            }
            GuiActionRequest::Back => {
                self.session.step_back()?;
                self.playing = false;
            }
            GuiActionRequest::Play { steps } => {
                let bounded = steps.clamp(1, MAX_PLAY_BURST_STEPS);
                self.session.run_steps(bounded)?;
                self.playing = true;
            }
            GuiActionRequest::Pause => {
                self.playing = false;
            }
            GuiActionRequest::Replay => {
                self.session.seek_to_step(0)?;
                self.playing = false;
            }
            GuiActionRequest::Seek { step } => {
                self.session.seek_to_step(step)?;
                self.playing = false;
            }
            GuiActionRequest::Branch { name } => {
                self.session.create_branch(name)?;
            }
            GuiActionRequest::Switch { name } => {
                self.session.switch_branch(&name)?;
            }
            GuiActionRequest::FaultClear => {
                self.session.clear_faults();
            }
            GuiActionRequest::ProfileReset => {
                self.session.reset_profiles();
            }
            GuiActionRequest::SelectFixture { fixture } => {
                self.session = StandSession::new(fixture.seed(), fixture.label());
                self.fixture = fixture;
                self.playing = false;
            }
        }
        Ok(self.snapshot())
    }
}

/// Interactive HTML5 application served at `GET /` (strict DOM textContent rendering, zero innerHTML).
pub const INTERACTIVE_GUI_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8"/>
<title>UCC Stand Interactive Console</title>
<style>
  body { font-family: system-ui, sans-serif; background: #0f172a; color: #e2e8f0; margin: 1.5rem; }
  .bar { display: flex; flex-wrap: wrap; gap: 0.5rem; align-items: center; margin-bottom: 1rem; }
  button, select, input { background: #1e293b; color: #f8fafc; border: 1px solid #475569; padding: 0.4rem 0.7rem; border-radius: 4px; cursor: pointer; }
  button:hover { background: #334155; }
  .grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(220px, 1fr)); gap: 0.75rem; margin-bottom: 1rem; }
  .card { background: #1e293b; border: 1px solid #334155; border-radius: 6px; padding: 0.75rem; }
  pre { background: #020617; padding: 0.75rem; border-radius: 6px; overflow: auto; max-height: 420px; }
  #err { color: #f87171; min-height: 1.2em; }
</style>
</head>
<body>
<h1>UCC Simulation Stand — Interactive Console</h1>
<div class="bar">
  <label for="fixture">Fixture:</label>
  <select id="fixture">
    <option value="mode-a-baseline">Mode A — Baseline (seed 1)</option>
    <option value="mode-a-thermal-stress">Mode A — Thermal Stress (seed 7)</option>
    <option value="mode-b-contention">Mode B — Multi-Actor Contention (seed 42)</option>
  </select>
  <button onclick="act({action:'select_fixture',fixture:document.getElementById('fixture').value})">Load Fixture</button>
  <button onclick="act({action:'play',steps:5})">Play (+5)</button>
  <button onclick="act({action:'pause'})">Pause</button>
  <button onclick="act({action:'step'})">Step</button>
  <button onclick="act({action:'back'})">Back</button>
  <button onclick="act({action:'replay'})">Replay (0)</button>
  <input id="seekStep" type="number" min="0" value="0" style="width:4.5rem"/>
  <button onclick="act({action:'seek',step:Number(document.getElementById('seekStep').value)||0})">Seek</button>
  <button onclick="act({action:'fault_clear'})">Clear Faults</button>
  <button onclick="act({action:'profile_reset'})">Reset Profiles</button>
</div>
<div id="err"></div>
<div class="grid" id="kpis"></div>
<pre id="inspector">Loading...</pre>
<script>
async function refresh() {
  const res = await fetch('/api/state');
  render(await res.json());
}
async function act(payload) {
  document.getElementById('err').textContent = '';
  const res = await fetch('/api/action', {
    method: 'POST',
    headers: {'Content-Type': 'application/json'},
    body: JSON.stringify(payload)
  });
  const data = await res.json();
  if (!res.ok) {
    document.getElementById('err').textContent = data.error || 'Action failed';
    return;
  }
  render(data);
}
function makeCard(title, value) {
  const card = document.createElement('div');
  card.className = 'card';
  const b = document.createElement('b');
  b.textContent = title;
  const v = document.createElement('div');
  v.textContent = String(value);
  card.appendChild(b);
  card.appendChild(v);
  return card;
}
function render(state) {
  document.getElementById('fixture').value = state.fixture;
  const insp = state.model.inspector;
  document.getElementById('seekStep').value = insp.current_step;
  const kpis = document.getElementById('kpis');
  kpis.replaceChildren(
    makeCard('Branch', insp.active_branch),
    makeCard('Step / Total', `${insp.current_step} / ${insp.total_steps}`),
    makeCard('Playing', state.playing ? 'RUNNING' : 'PAUSED'),
    makeCard('Oracle', typeof insp.verdict === 'string' ? insp.verdict : Object.keys(insp.verdict || {})[0] || JSON.stringify(insp.verdict))
  );
  document.getElementById('inspector').textContent = JSON.stringify(state.model, null, 2);
}
refresh();
</script>
</body>
</html>
"#;

/// Bound localhost HTTP server handle for `ucc-stand-ui --mode gui-serve`.
pub struct InteractiveGuiServer {
    listener: TcpListener,
    bound_addr: SocketAddr,
    controller: InteractiveGuiController,
}

impl InteractiveGuiServer {
    /// Binds to a loopback socket address (rejects non-loopback addresses fail-closed).
    pub fn bind(addr: SocketAddr, controller: InteractiveGuiController) -> io::Result<Self> {
        if !addr.ip().is_loopback() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("gui-serve only permits loopback addresses, refused `{addr}`"),
            ));
        }
        let listener = TcpListener::bind(addr)?;
        let bound_addr = listener.local_addr()?;
        Ok(Self {
            listener,
            bound_addr,
            controller,
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.bound_addr)
    }

    /// Serves a single HTTP request (useful for deterministic testing).
    pub fn serve_one(&mut self) -> io::Result<()> {
        let (stream, _) = self.listener.accept()?;
        handle_http_connection(stream, self.bound_addr, &mut self.controller)
    }

    /// Runs the interactive HTTP server loop, isolating per-connection I/O errors so a single
    /// malformed or aborted client connection never crashes the server.
    pub fn serve_forever(&mut self) -> io::Result<()> {
        loop {
            let stream = match self.listener.accept() {
                Ok((stream, _)) => stream,
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::Interrupted
                            | io::ErrorKind::ConnectionAborted
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::WouldBlock
                    ) =>
                {
                    let _ = writeln!(io::stderr(), "GUI accept transient error (ignored): {err}");
                    continue;
                }
                Err(err) => return Err(err),
            };
            if let Err(err) = handle_http_connection(stream, self.bound_addr, &mut self.controller)
            {
                let _ = writeln!(io::stderr(), "GUI connection error (ignored): {err}");
            }
        }
    }
}

fn read_bounded_line_with_deadline(
    reader: &mut BufReader<&TcpStream>,
    max_bytes: usize,
    deadline: Instant,
) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        if reader.buffer().is_empty() && !update_read_deadline(reader.get_ref(), deadline) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "HTTP request deadline exceeded",
            ));
        }
        let available = match reader.fill_buf() {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            let take = nl_pos + 1;
            if buf.len().saturating_add(take) > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "HTTP header line exceeds limit",
                ));
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        }
        let take = available.len();
        if buf.len().saturating_add(take) > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "HTTP header line exceeds limit",
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(take);
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 HTTP header"))
}

fn read_exact_with_deadline(
    reader: &mut BufReader<&TcpStream>,
    buf: &mut [u8],
    deadline: Instant,
) -> io::Result<()> {
    let mut read_total = 0usize;
    while read_total < buf.len() {
        if reader.buffer().is_empty() && !update_read_deadline(reader.get_ref(), deadline) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "HTTP body deadline exceeded",
            ));
        }
        match reader.read(&mut buf[read_total..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "incomplete request body",
                ));
            }
            Ok(n) => read_total += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn is_allowed_host(host: &str, bound_addr: SocketAddr) -> bool {
    let port = bound_addr.port();
    let host_lc = host.trim().to_ascii_lowercase();
    host_lc == format!("127.0.0.1:{port}")
        || host_lc == format!("localhost:{port}")
        || host_lc == format!("[::1]:{port}")
        || host_lc == "localhost"
        || host_lc == "127.0.0.1"
        || host_lc == "[::1]"
}

fn is_allowed_origin(origin: &str, bound_addr: SocketAddr) -> bool {
    let port = bound_addr.port();
    let orig_lc = origin.trim().to_ascii_lowercase();
    if orig_lc == format!("http://127.0.0.1:{port}")
        || orig_lc == format!("http://localhost:{port}")
        || orig_lc == format!("http://[::1]:{port}")
    {
        return true;
    }
    if port == 80 {
        return orig_lc == "http://127.0.0.1"
            || orig_lc == "http://localhost"
            || orig_lc == "http://[::1]";
    }
    false
}

fn is_valid_http_token(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            matches!(
                b,
                b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.'
                | b'^' | b'_' | b'`' | b'|' | b'~' | b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z'
            )
        })
}

fn update_read_deadline(stream: &TcpStream, deadline: Instant) -> bool {
    match deadline.checked_duration_since(Instant::now()) {
        Some(rem) if !rem.is_zero() => {
            let _ = stream.set_read_timeout(Some(rem));
            true
        }
        _ => false,
    }
}

fn handle_http_connection(
    stream: TcpStream,
    bound_addr: SocketAddr,
    controller: &mut InteractiveGuiController,
) -> io::Result<()> {
    handle_http_connection_with_timeout(stream, bound_addr, controller, SOCKET_IO_TIMEOUT)
}

fn handle_http_connection_with_timeout(
    stream: TcpStream,
    bound_addr: SocketAddr,
    controller: &mut InteractiveGuiController,
    timeout: Duration,
) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    let write_resp = |status: &str, content_type: &str, body: &[u8]| {
        write_http_response_with_deadline(
            &stream,
            status,
            content_type,
            body,
            Instant::now() + timeout,
        )
    };

    let mut reader = BufReader::new(&stream);
    let mut total_head_bytes = 0usize;
    let request_line =
        match read_bounded_line_with_deadline(&mut reader, MAX_HTTP_HEAD_BYTES, deadline) {
            Ok(Some(line)) => {
                total_head_bytes += line.len();
                line
            }
            Ok(None) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::InvalidInput => {
                return write_resp(
                    "431 Request Header Fields Too Large",
                    "application/json",
                    br#"{"error":"request line too large"}"#,
                );
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return write_resp(
                    "408 Request Timeout",
                    "application/json",
                    br#"{"error":"request timeout"}"#,
                );
            }
            Err(_) => {
                return write_resp(
                    "400 Bad Request",
                    "application/json",
                    br#"{"error":"malformed request line"}"#,
                );
            }
        };
    if !request_line.ends_with('\n') {
        return write_resp(
            "400 Bad Request",
            "application/json",
            br#"{"error":"incomplete request line"}"#,
        );
    }
    let req_stripped = request_line
        .strip_suffix("\r\n")
        .or_else(|| request_line.strip_suffix('\n'))
        .unwrap_or(&request_line);
    let mut parts = req_stripped.split(' ');
    let (Some(method), Some(path), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return write_resp(
            "400 Bad Request",
            "application/json",
            br#"{"error":"malformed request line"}"#,
        );
    };
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return write_resp(
            "400 Bad Request",
            "application/json",
            br#"{"error":"unsupported HTTP version"}"#,
        );
    }

    let mut content_length: Option<usize> = None;
    let mut host_header: Option<String> = None;
    let mut origin_header: Option<String> = None;
    let mut sec_fetch_site: Option<String> = None;
    let mut content_type: Option<String> = None;
    let mut header_count = 0usize;

    loop {
        let remaining = MAX_HTTP_HEAD_BYTES.saturating_sub(total_head_bytes);
        if remaining == 0 {
            return write_resp(
                "431 Request Header Fields Too Large",
                "application/json",
                br#"{"error":"request headers exceed limit"}"#,
            );
        }
        let header = match read_bounded_line_with_deadline(&mut reader, remaining, deadline) {
            Ok(Some(h)) => {
                total_head_bytes += h.len();
                h
            }
            Ok(None) => {
                return write_resp(
                    "400 Bad Request",
                    "application/json",
                    br#"{"error":"premature EOF in HTTP headers"}"#,
                );
            }
            Err(err) if err.kind() == io::ErrorKind::InvalidInput => {
                return write_resp(
                    "431 Request Header Fields Too Large",
                    "application/json",
                    br#"{"error":"request headers exceed limit"}"#,
                );
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return write_resp(
                    "408 Request Timeout",
                    "application/json",
                    br#"{"error":"request header timeout"}"#,
                );
            }
            Err(_) => {
                return write_resp(
                    "400 Bad Request",
                    "application/json",
                    br#"{"error":"malformed HTTP header"}"#,
                );
            }
        };
        if !header.ends_with('\n') {
            return write_resp(
                "400 Bad Request",
                "application/json",
                br#"{"error":"premature EOF in HTTP headers"}"#,
            );
        }
        let line = header
            .strip_suffix("\r\n")
            .or_else(|| header.strip_suffix('\n'))
            .unwrap_or(&header);
        if line.is_empty() {
            break;
        }
        if header_count >= MAX_HTTP_HEADERS {
            return write_resp(
                "431 Request Header Fields Too Large",
                "application/json",
                br#"{"error":"request headers exceed limit"}"#,
            );
        }
        header_count += 1;
        let Some((name, val)) = line.split_once(':') else {
            return write_resp(
                "400 Bad Request",
                "application/json",
                br#"{"error":"malformed header syntax"}"#,
            );
        };
        if !is_valid_http_token(name) {
            return write_resp(
                "400 Bad Request",
                "application/json",
                br#"{"error":"invalid header name"}"#,
            );
        }
        let val_trimmed = val.trim();
        if name.eq_ignore_ascii_case("transfer-encoding") {
            return write_resp(
                "501 Not Implemented",
                "application/json",
                br#"{"error":"Transfer-Encoding is not supported"}"#,
            );
        } else if name.eq_ignore_ascii_case("content-length") {
            if content_length.is_some() {
                return write_resp(
                    "400 Bad Request",
                    "application/json",
                    br#"{"error":"duplicate Content-Length header"}"#,
                );
            }
            match val_trimmed.parse::<usize>() {
                Ok(len) => content_length = Some(len),
                Err(_) => {
                    return write_resp(
                        "400 Bad Request",
                        "application/json",
                        br#"{"error":"invalid Content-Length header"}"#,
                    );
                }
            }
        } else if name.eq_ignore_ascii_case("host") {
            if host_header.is_some() {
                return write_resp(
                    "400 Bad Request",
                    "application/json",
                    br#"{"error":"duplicate Host header"}"#,
                );
            }
            host_header = Some(val_trimmed.to_string());
        } else if name.eq_ignore_ascii_case("origin") {
            if origin_header.is_some() {
                return write_resp(
                    "400 Bad Request",
                    "application/json",
                    br#"{"error":"duplicate Origin header"}"#,
                );
            }
            origin_header = Some(val_trimmed.to_string());
        } else if name.eq_ignore_ascii_case("sec-fetch-site") {
            if sec_fetch_site.is_some() {
                return write_resp(
                    "400 Bad Request",
                    "application/json",
                    br#"{"error":"duplicate Sec-Fetch-Site header"}"#,
                );
            }
            sec_fetch_site = Some(val_trimmed.to_ascii_lowercase());
        } else if name.eq_ignore_ascii_case("content-type") {
            if content_type.is_some() {
                return write_resp(
                    "400 Bad Request",
                    "application/json",
                    br#"{"error":"duplicate Content-Type header"}"#,
                );
            }
            content_type = Some(val_trimmed.to_ascii_lowercase());
        }
    }

    // DNS rebinding & CSRF guards (fail-closed: Host header is mandatory)
    let Some(ref host) = host_header else {
        return write_resp(
            "400 Bad Request",
            "application/json",
            br#"{"error":"missing Host header"}"#,
        );
    };
    if !is_allowed_host(host, bound_addr) {
        return write_resp(
            "403 Forbidden",
            "application/json",
            br#"{"error":"forbidden Host header"}"#,
        );
    }
    if let Some(ref origin) = origin_header {
        if !is_allowed_origin(origin, bound_addr) {
            return write_resp(
                "403 Forbidden",
                "application/json",
                br#"{"error":"forbidden cross-origin request"}"#,
            );
        }
    }
    if let Some(ref sfs) = sec_fetch_site {
        if sfs != "same-origin" && sfs != "none" {
            return write_resp(
                "403 Forbidden",
                "application/json",
                br#"{"error":"forbidden cross-site fetch"}"#,
            );
        }
    }

    match (method, path) {
        ("GET", "/") => write_resp(
            "200 OK",
            "text/html; charset=utf-8",
            INTERACTIVE_GUI_HTML.as_bytes(),
        ),
        ("GET", "/api/state") => {
            let body = serde_json::to_vec(&controller.snapshot())
                .map_err(|e| io::Error::other(e.to_string()))?;
            write_resp("200 OK", "application/json", &body)
        }
        ("POST", "/api/action") => {
            let ct_ok = content_type
                .as_deref()
                .and_then(|ct| ct.split(';').next())
                .map(str::trim)
                == Some("application/json");
            if !ct_ok {
                return write_resp(
                    "415 Unsupported Media Type",
                    "application/json",
                    br#"{"error":"Content-Type must be application/json"}"#,
                );
            }
            let len = content_length.unwrap_or(0);
            if len > MAX_HTTP_BODY_BYTES {
                return write_resp(
                    "413 Payload Too Large",
                    "application/json",
                    br#"{"error":"request body exceeds 16 KiB limit"}"#,
                );
            }
            let mut body = vec![0u8; len];
            if let Err(err) = read_exact_with_deadline(&mut reader, &mut body, deadline) {
                if matches!(
                    err.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) {
                    return write_resp(
                        "408 Request Timeout",
                        "application/json",
                        br#"{"error":"request body timeout"}"#,
                    );
                }
                return write_resp(
                    "400 Bad Request",
                    "application/json",
                    br#"{"error":"incomplete request body"}"#,
                );
            }
            match serde_json::from_slice::<GuiActionRequest>(&body) {
                Ok(req) => match controller.apply(req) {
                    Ok(state) => {
                        let out = serde_json::to_vec(&state)
                            .map_err(|e| io::Error::other(e.to_string()))?;
                        write_resp("200 OK", "application/json", &out)
                    }
                    Err(err) => {
                        let out = serde_json::to_vec(&serde_json::json!({
                            "error": err.to_string()
                        }))
                        .map_err(|e| io::Error::other(e.to_string()))?;
                        write_resp("400 Bad Request", "application/json", &out)
                    }
                },
                Err(err) => {
                    let out = serde_json::to_vec(&serde_json::json!({
                        "error": format!("invalid action payload: {err}")
                    }))
                    .map_err(|e| io::Error::other(e.to_string()))?;
                    write_resp("400 Bad Request", "application/json", &out)
                }
            }
        }
        _ => write_resp(
            "404 Not Found",
            "application/json",
            br#"{"error":"not found"}"#,
        ),
    }
}

fn write_all_with_deadline(
    mut stream: &TcpStream,
    mut buf: &[u8],
    deadline: Instant,
) -> io::Result<()> {
    while !buf.is_empty() {
        let Some(rem) = deadline
            .checked_duration_since(Instant::now())
            .filter(|rem| !rem.is_zero())
        else {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "overall response write deadline exceeded",
            ));
        };
        let _ = stream.set_write_timeout(Some(rem));
        match stream.write(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write response bytes to stream",
                ));
            }
            Ok(n) => buf = &buf[n..],
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn write_vectored_all_with_deadline(
    mut stream: &TcpStream,
    mut head: &[u8],
    mut body: &[u8],
    deadline: Instant,
) -> io::Result<()> {
    while !head.is_empty() || !body.is_empty() {
        let Some(rem) = deadline
            .checked_duration_since(Instant::now())
            .filter(|rem| !rem.is_zero())
        else {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "overall response write deadline exceeded",
            ));
        };
        let _ = stream.set_write_timeout(Some(rem));
        let res = if !head.is_empty() && !body.is_empty() {
            let slices = [io::IoSlice::new(head), io::IoSlice::new(body)];
            stream.write_vectored(&slices)
        } else if !head.is_empty() {
            stream.write(head)
        } else {
            stream.write(body)
        };
        match res {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write response bytes to stream",
                ));
            }
            Ok(n) => {
                if n <= head.len() {
                    head = &head[n..];
                } else {
                    let body_written = n - head.len();
                    head = &[];
                    body = &body[body_written..];
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn write_http_response_with_deadline(
    mut stream: &TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
    deadline: Instant,
) -> io::Result<()> {
    let mut head_buf = [0u8; 512];
    let mut cur = io::Cursor::new(&mut head_buf[..]);
    write!(
        cur,
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nX-Frame-Options: DENY\r\nX-Content-Type-Options: nosniff\r\nContent-Security-Policy: default-src 'self' 'unsafe-inline'; frame-ancestors 'none'\r\n\r\n",
        body.len()
    )?;
    let head_len = cur.position() as usize;
    if head_len + body.len() <= head_buf.len() {
        head_buf[head_len..head_len + body.len()].copy_from_slice(body);
        write_all_with_deadline(stream, &head_buf[..head_len + body.len()], deadline)?;
    } else {
        write_vectored_all_with_deadline(stream, &head_buf[..head_len], body, deadline)?;
    }
    // All response bytes have already been written to the TcpStream.
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    fn http_request(addr: SocketAddr, req: &str) -> (String, String) {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(SOCKET_IO_TIMEOUT)).unwrap();
        s.write_all(req.as_bytes()).unwrap();
        s.flush().unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        let (head, body) = resp.split_once("\r\n\r\n").unwrap();
        (head.to_string(), body.to_string())
    }

    #[test]
    fn gui_server_supports_mode_a_b_fixture_selection_play_step_seek_and_inspect() {
        let ctrl = InteractiveGuiController::new(StandFixturePreset::ModeABaseline);
        let mut server = InteractiveGuiServer::bind("127.0.0.1:0".parse().unwrap(), ctrl).unwrap();
        let addr = server.local_addr().unwrap();

        let handle = thread::spawn(move || {
            for _ in 0..8 {
                server.serve_one().unwrap();
            }
        });

        // 1. GET / serves interactive HTML with security headers and zero innerHTML
        let (h1, b1) = http_request(
            addr,
            &format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n", addr.port()),
        );
        assert!(h1.starts_with("HTTP/1.1 200 OK"));
        assert!(h1.contains("X-Frame-Options: DENY"));
        assert!(b1.contains("UCC Simulation Stand — Interactive Console"));
        assert!(!b1.contains("innerHTML"));

        // 2. Select Mode B fixture
        let payload = r#"{"action":"select_fixture","fixture":"mode-b-contention"}"#;
        let (h2, b2) = http_request(
            addr,
            &format!(
                "POST /api/action HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                addr.port(),
                payload.len(),
                payload
            ),
        );
        assert!(h2.starts_with("HTTP/1.1 200 OK"));
        let st2: InteractiveGuiState = serde_json::from_str(&b2).unwrap();
        assert_eq!(st2.fixture, StandFixturePreset::ModeBContention);
        assert_eq!(st2.model.inspector.current_step, 0);

        // 3. Play (+4 steps)
        let payload = r#"{"action":"play","steps":4}"#;
        let (h3, b3) = http_request(
            addr,
            &format!(
                "POST /api/action HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                addr.port(),
                payload.len(),
                payload
            ),
        );
        assert!(h3.starts_with("HTTP/1.1 200 OK"));
        let st3: InteractiveGuiState = serde_json::from_str(&b3).unwrap();
        assert!(st3.playing);
        assert_eq!(st3.model.inspector.current_step, 4);

        // 4. Seek to step 2
        let payload = r#"{"action":"seek","step":2}"#;
        let (h4, b4) = http_request(
            addr,
            &format!(
                "POST /api/action HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                addr.port(),
                payload.len(),
                payload
            ),
        );
        assert!(h4.starts_with("HTTP/1.1 200 OK"));
        let st4: InteractiveGuiState = serde_json::from_str(&b4).unwrap();
        assert!(!st4.playing);
        assert_eq!(st4.model.inspector.current_step, 2);

        // 5. GET /api/state reflects step 2
        let (h5, b5) = http_request(
            addr,
            &format!(
                "GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
                addr.port()
            ),
        );
        assert!(h5.starts_with("HTTP/1.1 200 OK"));
        let st5: InteractiveGuiState = serde_json::from_str(&b5).unwrap();
        assert_eq!(st5.model.inspector.current_step, 2);

        // 6. DNS rebinding foreign Host rejected with 403
        let (h6, _) = http_request(
            addr,
            "GET /api/state HTTP/1.1\r\nHost: evil.example\r\n\r\n",
        );
        assert!(h6.starts_with("HTTP/1.1 403 Forbidden"));

        // 7. Cross-origin POST rejected with 403 Forbidden
        let (h7, _) = http_request(
            addr,
            &format!(
                "POST /api/action HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: https://evil.example\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{{}}",
                addr.port()
            ),
        );
        assert!(
            h7.starts_with("HTTP/1.1 403 Forbidden"),
            "expected 403, got: {h7}"
        );

        // 8. Same-origin POST with non-JSON Content-Type rejected with 415 Unsupported Media Type
        let (h8, _) = http_request(
            addr,
            &format!(
                "POST /api/action HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: text/plain\r\nContent-Length: 2\r\n\r\n{{}}",
                addr.port()
            ),
        );
        assert!(
            h8.starts_with("HTTP/1.1 415 Unsupported Media Type"),
            "expected 415, got: {h8}"
        );

        handle.join().unwrap();
    }

    #[test]
    fn gui_server_refuses_non_loopback_bind() {
        let ctrl = InteractiveGuiController::new(StandFixturePreset::ModeABaseline);
        let res = InteractiveGuiServer::bind("0.0.0.0:0".parse().unwrap(), ctrl);
        assert!(res.is_err());
    }

    #[test]
    fn gui_server_returns_408_on_slow_drip_head_and_body() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_handle = thread::spawn(move || {
            let mut ctrl = InteractiveGuiController::new(StandFixturePreset::ModeABaseline);
            for _ in 0..2 {
                let (stream, _) = listener.accept().unwrap();
                let _ = handle_http_connection_with_timeout(
                    stream,
                    addr,
                    &mut ctrl,
                    Duration::from_millis(160),
                );
            }
        });

        // 1. Real slow-drip request-line (1 byte every 30ms < 160ms timeout) MUST still hit
        // the overall 160ms deadline well before the 900ms drip stream finishes.
        let mut s1 = TcpStream::connect(addr).unwrap();
        s1.set_nodelay(true).unwrap();
        s1.set_read_timeout(Some(SOCKET_IO_TIMEOUT)).unwrap();
        s1.write_all(b"GET /api/state?p=").unwrap();
        s1.flush().unwrap();
        let mut w1 = s1.try_clone().unwrap();
        let stop1 = Arc::new(AtomicBool::new(false));
        let stop1_w = Arc::clone(&stop1);
        let t1 = Instant::now();
        let writer1 = thread::spawn(move || {
            for _ in 0..30 {
                if stop1_w.load(Ordering::Relaxed) {
                    break;
                }
                thread::sleep(Duration::from_millis(30));
                if w1.write_all(b"a").is_err() || w1.flush().is_err() {
                    break;
                }
            }
        });
        let mut r1 = String::new();
        let _ = s1.read_to_string(&mut r1);
        let elapsed1 = t1.elapsed();
        stop1.store(true, Ordering::Relaxed);
        writer1.join().unwrap();
        assert!(
            r1.starts_with("HTTP/1.1 408 Request Timeout"),
            "expected 408 for slow-drip head, got: {r1:?}"
        );
        assert!(
            elapsed1 < Duration::from_millis(700),
            "slow-drip head bypassed overall deadline: elapsed={elapsed1:?}"
        );

        // 2. Real slow-drip POST body (1 byte every 30ms < 160ms timeout) MUST hit 408
        // Request Timeout (not 400 Bad Request) under the overall 160ms deadline.
        let mut s2 = TcpStream::connect(addr).unwrap();
        s2.set_nodelay(true).unwrap();
        s2.set_read_timeout(Some(SOCKET_IO_TIMEOUT)).unwrap();
        let head = format!(
            "POST /api/action HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nContent-Length: 40\r\n\r\n{{\"action\":",
            addr.port()
        );
        s2.write_all(head.as_bytes()).unwrap();
        s2.flush().unwrap();
        let mut w2 = s2.try_clone().unwrap();
        let stop2 = Arc::new(AtomicBool::new(false));
        let stop2_w = Arc::clone(&stop2);
        let t2 = Instant::now();
        let writer2 = thread::spawn(move || {
            for _ in 0..28 {
                if stop2_w.load(Ordering::Relaxed) {
                    break;
                }
                thread::sleep(Duration::from_millis(30));
                if w2.write_all(b" ").is_err() || w2.flush().is_err() {
                    break;
                }
            }
        });
        let mut r2 = String::new();
        let _ = s2.read_to_string(&mut r2);
        let elapsed2 = t2.elapsed();
        stop2.store(true, Ordering::Relaxed);
        writer2.join().unwrap();
        assert!(
            r2.starts_with("HTTP/1.1 408 Request Timeout"),
            "expected 408 for slow-drip body, got: {r2:?}"
        );
        assert!(
            elapsed2 < Duration::from_millis(700),
            "slow-drip body bypassed overall deadline: elapsed={elapsed2:?}"
        );

        srv_handle.join().unwrap();
    }

    #[test]
    fn write_http_response_enforces_cumulative_write_deadline() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let client_handle = thread::spawn(move || {
            let _client = TcpStream::connect(addr).unwrap();
            let hold_until = Instant::now() + Duration::from_secs(2);
            while !stop_c.load(Ordering::Relaxed) && Instant::now() < hold_until {
                thread::sleep(Duration::from_millis(10));
            }
        });
        let (server_stream, _) = listener.accept().unwrap();
        // Large payload exceeds loopback TCP send+recv buffers, forcing backpressure + write timeout.
        let large_body = vec![b'x'; 16 * 1024 * 1024];
        let started = Instant::now();
        let deadline = started + Duration::from_millis(120);
        let err = write_http_response_with_deadline(
            &server_stream,
            "200 OK",
            "application/octet-stream",
            &large_body,
            deadline,
        )
        .expect_err("stalled reader must trigger cumulative write deadline");
        let elapsed = started.elapsed();
        stop.store(true, Ordering::Relaxed);
        client_handle.join().unwrap();
        assert!(
            matches!(
                err.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ),
            "expected TimedOut/WouldBlock, got {err:?}"
        );
        assert!(
            elapsed < Duration::from_millis(700),
            "write deadline took too long: {elapsed:?}"
        );
    }
}
