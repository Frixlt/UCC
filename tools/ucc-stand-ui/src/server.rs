// SPDX-License-Identifier: GPL-3.0-or-later
//! Interactive localhost HTTP GUI server for `ucc-stand-ui` (`STAND.GUI`).
//!
//! Serves an interactive HTML5/SVG simulation console bound strictly to loopback (`127.0.0.1`)
//! with Mode A/B fixture selection, Play/Pause/Step/Seek/Replay/Branch controls, and live
//! JSON state inspection backed by an isolated [`StandSession`].

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};

use serde::{Deserialize, Serialize};

use crate::gui::{build_gui_frame_model, GuiFrameModel};
use crate::session::{StandSession, StandUiError};

const MAX_HTTP_BODY_BYTES: usize = 16 * 1024;
const MAX_PLAY_BURST_STEPS: usize = 64;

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
    /// Deterministic seed associated with this preset.
    pub const fn seed(self) -> u64 {
        match self {
            Self::ModeABaseline => 1,
            Self::ModeAThermalStress => 7,
            Self::ModeBContention => 42,
        }
    }

    /// Human-readable session label.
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
    /// Creates a new isolated GUI controller for the given fixture preset.
    pub fn new(fixture: StandFixturePreset) -> Self {
        Self {
            fixture,
            playing: false,
            session: StandSession::new(fixture.seed(), fixture.label()),
        }
    }

    /// Creates a controller wrapping an existing [`StandSession`].
    pub fn from_session(session: StandSession) -> Self {
        Self {
            fixture: StandFixturePreset::ModeABaseline,
            playing: false,
            session,
        }
    }

    /// Current interactive state snapshot.
    pub fn snapshot(&self) -> InteractiveGuiState {
        InteractiveGuiState {
            fixture: self.fixture,
            playing: self.playing,
            model: build_gui_frame_model(&self.session),
        }
    }

    /// Applies an interactive GUI action to the isolated session and returns the updated state.
    pub fn apply(&mut self, req: GuiActionRequest) -> Result<InteractiveGuiState, StandUiError> {
        match req {
            GuiActionRequest::Step => {
                self.session.step_forward()?;
            }
            GuiActionRequest::Back => {
                self.playing = false;
                self.session.step_back()?;
            }
            GuiActionRequest::Play { steps } => {
                self.playing = true;
                let bounded = steps.clamp(1, MAX_PLAY_BURST_STEPS);
                self.session.run_steps(bounded)?;
            }
            GuiActionRequest::Pause => {
                self.playing = false;
            }
            GuiActionRequest::Replay => {
                self.playing = false;
                self.session.seek_to_step(0)?;
            }
            GuiActionRequest::Seek { step } => {
                self.playing = false;
                self.session.seek_to_step(step)?;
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
                self.fixture = fixture;
                self.playing = false;
                self.session = StandSession::new(fixture.seed(), fixture.label());
            }
        }
        Ok(self.snapshot())
    }
}

/// Interactive HTML5 application served at `GET /`.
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
function render(state) {
  document.getElementById('fixture').value = state.fixture;
  const m = state.model;
  document.getElementById('seekStep').value = m.inspector.current_step;
  document.getElementById('kpis').innerHTML =
    `<div class="card"><b>Branch</b><div>${m.inspector.active_branch}</div></div>` +
    `<div class="card"><b>Step / Total</b><div>${m.inspector.current_step} / ${m.inspector.total_frames}</div></div>` +
    `<div class="card"><b>Playing</b><div>${state.playing ? 'RUNNING' : 'PAUSED'}</div></div>` +
    `<div class="card"><b>Oracle</b><div>${m.inspector.oracle_passed ? 'PASS' : 'FAIL'}</div></div>`;
  document.getElementById('inspector').textContent = JSON.stringify(m, null, 2);
}
refresh();
</script>
</body>
</html>
"#;

/// Bound localhost HTTP server handle for `ucc-stand-ui --mode gui-serve`.
pub struct InteractiveGuiServer {
    listener: TcpListener,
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
        Ok(Self {
            listener,
            controller,
        })
    }

    /// Actual bound socket address (useful when binding to port `0` in tests).
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Serves a single HTTP request (useful for deterministic testing).
    pub fn serve_one(&mut self) -> io::Result<()> {
        let (stream, _) = self.listener.accept()?;
        handle_http_connection(stream, &mut self.controller)
    }

    /// Runs the interactive HTTP server loop until the listener fails or process exits.
    pub fn serve_forever(&mut self) -> io::Result<()> {
        loop {
            self.serve_one()?;
        }
    }
}

fn handle_http_connection(
    mut stream: TcpStream,
    controller: &mut InteractiveGuiController,
) -> io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(());
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");

    let mut content_length: usize = 0;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 {
            break;
        }
        let trimmed = header.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, val)) = trimmed.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = val.trim().parse::<usize>().unwrap_or(0);
            }
        }
    }

    match (method, path) {
        ("GET", "/") => write_http_response(
            &mut stream,
            "200 OK",
            "text/html; charset=utf-8",
            INTERACTIVE_GUI_HTML.as_bytes(),
        ),
        ("GET", "/api/state") => {
            let body = serde_json::to_vec(&controller.snapshot())
                .map_err(|e| io::Error::other(e.to_string()))?;
            write_http_response(&mut stream, "200 OK", "application/json", &body)
        }
        ("POST", "/api/action") => {
            if content_length > MAX_HTTP_BODY_BYTES {
                let err = br#"{"error":"request body exceeds 16 KiB limit"}"#;
                return write_http_response(
                    &mut stream,
                    "413 Payload Too Large",
                    "application/json",
                    err,
                );
            }
            let mut body = vec![0u8; content_length];
            reader.read_exact(&mut body)?;
            match serde_json::from_slice::<GuiActionRequest>(&body) {
                Ok(req) => match controller.apply(req) {
                    Ok(state) => {
                        let out = serde_json::to_vec(&state)
                            .map_err(|e| io::Error::other(e.to_string()))?;
                        write_http_response(&mut stream, "200 OK", "application/json", &out)
                    }
                    Err(err) => {
                        let out = serde_json::to_vec(&serde_json::json!({
                            "error": err.to_string()
                        }))
                        .map_err(|e| io::Error::other(e.to_string()))?;
                        write_http_response(
                            &mut stream,
                            "400 Bad Request",
                            "application/json",
                            &out,
                        )
                    }
                },
                Err(err) => {
                    let out = serde_json::to_vec(&serde_json::json!({
                        "error": format!("invalid action payload: {err}")
                    }))
                    .map_err(|e| io::Error::other(e.to_string()))?;
                    write_http_response(&mut stream, "400 Bad Request", "application/json", &out)
                }
            }
        }
        _ => write_http_response(
            &mut stream,
            "404 Not Found",
            "application/json",
            br#"{"error":"not found"}"#,
        ),
    }
}

fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    fn http_request(addr: SocketAddr, req: &str) -> (String, String) {
        let mut s = TcpStream::connect(addr).unwrap();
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
            for _ in 0..5 {
                server.serve_one().unwrap();
            }
        });

        // 1. GET / serves interactive HTML
        let (h1, b1) = http_request(addr, "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(h1.starts_with("HTTP/1.1 200 OK"));
        assert!(b1.contains("UCC Simulation Stand — Interactive Console"));

        // 2. Select Mode B fixture
        let payload = r#"{"action":"select_fixture","fixture":"mode-b-contention"}"#;
        let (h2, b2) = http_request(
            addr,
            &format!(
                "POST /api/action HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{}",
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
                "POST /api/action HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{}",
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
                "POST /api/action HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{}",
                payload.len(),
                payload
            ),
        );
        assert!(h4.starts_with("HTTP/1.1 200 OK"));
        let st4: InteractiveGuiState = serde_json::from_str(&b4).unwrap();
        assert!(!st4.playing);
        assert_eq!(st4.model.inspector.current_step, 2);

        // 5. GET /api/state reflects step 2
        let (h5, b5) = http_request(addr, "GET /api/state HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(h5.starts_with("HTTP/1.1 200 OK"));
        let st5: InteractiveGuiState = serde_json::from_str(&b5).unwrap();
        assert_eq!(st5.model.inspector.current_step, 2);

        handle.join().unwrap();
    }

    #[test]
    fn gui_server_refuses_non_loopback_bind() {
        let ctrl = InteractiveGuiController::new(StandFixturePreset::ModeABaseline);
        let res = InteractiveGuiServer::bind("0.0.0.0:0".parse().unwrap(), ctrl);
        assert!(res.is_err());
    }
}
