// SPDX-License-Identifier: GPL-3.0-or-later
//! Interactive localhost HTTP GUI server for `ucc-stand-ui` (`STAND.GUI`).
//!
//! Serves an interactive HTML5/SVG simulation console bound strictly to loopback (`127.0.0.1` / `::1`)
//! with Mode A/B fixture selection, Play/Pause/Step/Seek/Replay/Branch controls, and live
//! JSON state inspection backed by an isolated [`StandSession`].

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::gui::{build_gui_frame_model, GuiFrameModel};
#[cfg(test)]
use crate::session::MAX_PLAY_BURST_STEPS;
use crate::session::{
    OperationStatus, PlaybackClock, PlaybackControl, PlaybackPhase, StandSession, StandUiError,
};

const MAX_HTTP_HEAD_BYTES: usize = 8 * 1024;
const MAX_HTTP_HEADERS: usize = 64;
const MAX_HTTP_BODY_BYTES: usize = 16 * 1024;
const MAX_CONCURRENT_CONNECTIONS: usize = 8;
const SOCKET_IO_TIMEOUT: Duration = Duration::from_secs(5);
const GRACEFUL_CLOSE_DRAIN_BYTES: usize = 4 * 1024;
const GRACEFUL_CLOSE_DRAIN_TIMEOUT: Duration = Duration::from_millis(50);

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

    pub const fn from_seed(seed: u64) -> Option<Self> {
        match seed {
            1 => Some(Self::ModeABaseline),
            7 => Some(Self::ModeAThermalStress),
            42 => Some(Self::ModeBContention),
            _ => None,
        }
    }
}

/// Interactive GUI state payload returned by `GET /api/state` and `POST /api/action`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InteractiveGuiState {
    pub state_rev: u64,
    pub fixture: StandFixturePreset,
    pub seed: u64,
    pub seed_str: String,
    pub custom_session: bool,
    pub playing: bool,
    pub operation_status: OperationStatus,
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
    Stop,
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
    custom_session: bool,
    state_rev: u64,
    playback_clock: PlaybackClock,
    session: StandSession,
}

impl InteractiveGuiController {
    pub fn new(fixture: StandFixturePreset) -> Self {
        Self {
            fixture,
            custom_session: false,
            state_rev: 0,
            playback_clock: PlaybackClock::new(),
            session: StandSession::new(fixture.seed(), fixture.label()),
        }
    }

    pub fn from_session(session: StandSession) -> Self {
        let matched = StandFixturePreset::from_seed(session.seed())
            .filter(|preset| preset.label() == session.scenario_name());
        Self {
            fixture: matched.unwrap_or(StandFixturePreset::ModeABaseline),
            custom_session: matched.is_none(),
            state_rev: 0,
            playback_clock: PlaybackClock::new(),
            session,
        }
    }

    /// Attaches a custom deterministic [`PlaybackClock`] for cooperative pause/stop
    /// and step-boundary observation.
    pub fn with_playback_clock(mut self, playback_clock: PlaybackClock) -> Self {
        self.playback_clock = playback_clock;
        self
    }

    /// Returns a cloneable [`PlaybackControl`] handle linked to this controller's clock.
    pub fn playback_control(&self) -> PlaybackControl {
        self.playback_clock.control()
    }

    /// Returns the live unified [`OperationStatus`] shared with `/api/state`.
    pub fn operation_status(&self) -> OperationStatus {
        self.playback_clock.status()
    }

    /// Returns the server-side monotonic state revision counter.
    pub fn state_rev(&self) -> u64 {
        self.state_rev
    }

    pub fn snapshot(&self) -> InteractiveGuiState {
        let seed = self.session.seed();
        let operation_status = self.playback_clock.status();
        InteractiveGuiState {
            state_rev: self.state_rev,
            fixture: self.fixture,
            seed,
            seed_str: seed.to_string(),
            custom_session: self.custom_session,
            playing: operation_status.playing,
            operation_status,
            model: build_gui_frame_model(&self.session),
        }
    }

    fn preserve_non_failed_phase_synced(&self) {
        let mut st = self.playback_clock.status();
        if st.phase == PlaybackPhase::Failed {
            st.mark_idle();
        } else {
            st.playing = false;
        }
        self.playback_clock.set_status_synced(st);
    }

    /// Applies an interactive GUI action atomically (pre-validating frame capacity for `Play`
    /// and transitioning [`OperationStatus`] to `Failed` with `playing: false` on any error).
    pub fn apply(&mut self, req: GuiActionRequest) -> Result<InteractiveGuiState, StandUiError> {
        let res: Result<(), StandUiError> = (|| match req {
            GuiActionRequest::Step => {
                self.session.step_forward()?;
                let mut st = self.playback_clock.status();
                st.mark_completed(1);
                self.playback_clock.set_status_synced(st);
                Ok(())
            }
            GuiActionRequest::Back => {
                self.session.step_back()?;
                let mut st = self.playback_clock.status();
                st.mark_paused();
                self.playback_clock.set_status_synced(st);
                Ok(())
            }
            GuiActionRequest::Play { steps } => {
                self.session.play_steps(steps, &mut self.playback_clock)?;
                Ok(())
            }
            GuiActionRequest::Pause => {
                let mut st = self.playback_clock.status();
                st.mark_paused();
                self.playback_clock.set_status_synced(st);
                Ok(())
            }
            GuiActionRequest::Stop => {
                let mut st = self.playback_clock.status();
                st.mark_stopped();
                self.playback_clock.set_status_synced(st);
                Ok(())
            }
            GuiActionRequest::Replay => {
                self.session.seek_to_step(0)?;
                self.playback_clock
                    .set_status_synced(OperationStatus::idle());
                Ok(())
            }
            GuiActionRequest::Seek { step } => {
                self.session.seek_to_step(step)?;
                let mut st = self.playback_clock.status();
                st.mark_paused();
                self.playback_clock.set_status_synced(st);
                Ok(())
            }
            GuiActionRequest::Branch { name } => {
                self.session.create_branch(name)?;
                self.preserve_non_failed_phase_synced();
                Ok(())
            }
            GuiActionRequest::Switch { name } => {
                self.session.switch_branch(&name)?;
                self.preserve_non_failed_phase_synced();
                Ok(())
            }
            GuiActionRequest::FaultClear => {
                self.session.clear_faults();
                self.preserve_non_failed_phase_synced();
                Ok(())
            }
            GuiActionRequest::ProfileReset => {
                self.session.reset_profiles();
                self.preserve_non_failed_phase_synced();
                Ok(())
            }
            GuiActionRequest::SelectFixture { fixture } => {
                let max_frames = self.session.max_frames_per_branch();
                let max_branches = self.session.max_branches();
                let step_dt_ns = self.session.step_dt_ns();
                self.session = StandSession::new(fixture.seed(), fixture.label())
                    .with_limits(max_frames, max_branches)
                    .with_step_dt_ns(step_dt_ns);
                self.fixture = fixture;
                self.custom_session = false;
                self.playback_clock
                    .set_status_synced(OperationStatus::idle());
                Ok(())
            }
        })();
        self.state_rev = self.state_rev.saturating_add(1);
        if let Err(err) = res {
            let mut failed = self.playback_clock.status();
            failed.mark_failed();
            self.playback_clock.set_status_synced(failed);
            return Err(err);
        }
        Ok(self.snapshot())
    }
}

/// Interactive HTML5 application served at `GET /` (strict DOM textContent rendering, zero innerHTML).
macro_rules! interactive_gui_style_lit {
    () => {
        r#"
  body { font-family: system-ui, sans-serif; background: #0f172a; color: #e2e8f0; margin: 1.5rem; }
  .bar { display: flex; flex-wrap: wrap; gap: 0.5rem; align-items: center; margin-bottom: 1rem; }
  button, select, input { background: #1e293b; color: #f8fafc; border: 1px solid #475569; padding: 0.4rem 0.7rem; border-radius: 4px; cursor: pointer; }
  button:hover { background: #334155; }
  button:disabled { opacity: 0.55; cursor: not-allowed; }
  .grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(220px, 1fr)); gap: 0.75rem; margin-bottom: 1rem; }
  .card { background: #1e293b; border: 1px solid #334155; border-radius: 6px; padding: 0.75rem; }
  pre { background: #020617; padding: 0.75rem; border-radius: 6px; overflow: auto; max-height: 420px; }
  #err { color: #f87171; min-height: 1.2em; }
  .seek-input { width: 4.5rem; }
  .branch-input { width: 8.5rem; }
"#
    };
}

macro_rules! interactive_gui_script_lit {
    () => {
        r#"
function stripBidi(s) {
  return String(s).replace(/[\u061C\u200E\u200F\u202A-\u202E\u2066-\u2069]/g, '');
}
let reqSeq = 0;
let lastAppliedStateRev = 0;
let actionQueue = Promise.resolve();
let inFlightActions = 0;
function setActionButtonsDisabled(disabled) {
  document.querySelectorAll('.bar button').forEach((btn) => {
    if (btn.id === 'btnPause' || btn.id === 'btnStop') return;
    btn.disabled = disabled;
  });
}
async function refresh(preserveErr) {
  const seq = ++reqSeq;
  const errEl = document.getElementById('err');
  if (!preserveErr) errEl.textContent = '';
  try {
    const res = await fetch('/api/state');
    let data = null;
    try {
      data = await res.json();
    } catch (_) {
      data = null;
    }
    if (data && typeof data.state_rev === 'number') {
      if (data.state_rev < lastAppliedStateRev) return;
      if (data.state_rev === lastAppliedStateRev && seq !== reqSeq) return;
      lastAppliedStateRev = data.state_rev;
    } else if (seq !== reqSeq) {
      return;
    }
    if (!res.ok) {
      errEl.textContent = stripBidi((data && data.error) || `Refresh failed (${res.status})`);
      return;
    }
    if (!data) {
      errEl.textContent = 'Refresh failed: invalid JSON response';
      return;
    }
    render(data);
  } catch (e) {
    if (seq !== reqSeq) return;
    errEl.textContent = stripBidi((e && e.message) ? `Refresh failed: ${e.message}` : 'Refresh failed');
  }
}
async function runAction(payload) {
  const seq = ++reqSeq;
  const errEl = document.getElementById('err');
  errEl.textContent = '';
  try {
    const res = await fetch('/api/action', {
      method: 'POST',
      headers: {'Content-Type': 'application/json'},
      body: JSON.stringify(payload)
    });
    let data = null;
    try {
      data = await res.json();
    } catch (_) {
      data = null;
    }
    if (data && typeof data.state_rev === 'number') {
      if (data.state_rev < lastAppliedStateRev) return;
      if (data.state_rev === lastAppliedStateRev && seq !== reqSeq) return;
      lastAppliedStateRev = data.state_rev;
    } else if (seq !== reqSeq) {
      return;
    }
    if (!res.ok) {
      errEl.textContent = stripBidi((data && data.error) || `Action failed (${res.status})`);
      if (data && typeof data.playing === 'boolean') {
        updatePlayingCard(data.playing);
      }
      if (data && data.operation_status && data.operation_status.phase) {
        const el = document.getElementById('playingValue');
        if (el) el.textContent = stripBidi(String(data.operation_status.phase).toUpperCase());
      }
      await refresh(true);
      return;
    }
    if (!data) {
      errEl.textContent = 'Action failed: invalid JSON response';
      await refresh(true);
      return;
    }
    render(data);
  } catch (e) {
    if (seq !== reqSeq) return;
    errEl.textContent = stripBidi((e && e.message) ? `Action failed: ${e.message}` : 'Action failed');
    await refresh(true);
  }
}
function act(payload) {
  inFlightActions += 1;
  setActionButtonsDisabled(true);
  const run = async () => {
    try {
      await runAction(payload);
    } finally {
      inFlightActions -= 1;
      if (inFlightActions === 0) setActionButtonsDisabled(false);
    }
  };
  actionQueue = actionQueue.then(run, run);
  return actionQueue;
}
function makeCard(title, value, valueId) {
  const card = document.createElement('div');
  card.className = 'card';
  const b = document.createElement('b');
  b.textContent = stripBidi(title);
  const v = document.createElement('div');
  if (valueId) v.id = valueId;
  v.textContent = stripBidi(value);
  card.appendChild(b);
  card.appendChild(v);
  return card;
}
function updatePlayingCard(playing) {
  const el = document.getElementById('playingValue');
  if (el) el.textContent = playing ? 'RUNNING' : 'PAUSED';
}
function render(state) {
  const seedLabel = state.seed_str ?? state.seed;
  const fixtureSel = document.getElementById('fixture');
  let customOpt = document.getElementById('customFixtureOpt');
  if (state.custom_session) {
    if (!customOpt) {
      customOpt = document.createElement('option');
      customOpt.id = 'customFixtureOpt';
      customOpt.value = 'custom';
      customOpt.disabled = true;
      fixtureSel.insertBefore(customOpt, fixtureSel.firstChild);
    }
    customOpt.textContent = stripBidi(`Custom (seed ${seedLabel})`);
    fixtureSel.value = 'custom';
  } else {
    if (customOpt) customOpt.remove();
    fixtureSel.value = state.fixture;
  }
  const insp = state.model.inspector;
  document.getElementById('seekStep').value = insp.current_step;
  const branchSelect = document.getElementById('branchSelect');
  branchSelect.replaceChildren(...(insp.branch_names || []).map((name) => {
    const opt = document.createElement('option');
    opt.value = name;
    opt.textContent = stripBidi(name);
    return opt;
  }));
  branchSelect.value = insp.active_branch;
  const kpis = document.getElementById('kpis');
  kpis.replaceChildren(
    makeCard('Fixture / Seed', state.custom_session ? `custom (seed ${seedLabel})` : `${state.fixture} (seed ${seedLabel})`),
    makeCard('Branch', insp.active_branch),
    makeCard('Step / Total', `${insp.current_step} / ${Math.max(0, insp.total_steps - 1)}`),
    makeCard('Status', (state.operation_status && state.operation_status.phase) ? String(state.operation_status.phase).toUpperCase() : (state.playing ? 'RUNNING' : 'PAUSED'), 'playingValue'),
    makeCard('Oracle', typeof insp.verdict === 'string' ? insp.verdict : Object.keys(insp.verdict || {})[0] || JSON.stringify(insp.verdict))
  );
  document.getElementById('inspector').textContent = stripBidi(JSON.stringify(state.model, null, 2));
}
document.getElementById('btnLoadFixture').addEventListener('click', () => {
  const f = document.getElementById('fixture').value;
  if (f !== 'custom') act({action:'select_fixture',fixture:f});
});
document.getElementById('btnPlay').addEventListener('click', () => act({action:'play',steps:5}));
document.getElementById('btnPause').addEventListener('click', () => runAction({action:'pause'}));
document.getElementById('btnStop').addEventListener('click', () => runAction({action:'stop'}));
document.getElementById('btnStep').addEventListener('click', () => act({action:'step'}));
document.getElementById('btnBack').addEventListener('click', () => act({action:'back'}));
document.getElementById('btnReplay').addEventListener('click', () => act({action:'replay'}));
document.getElementById('btnSeek').addEventListener('click', () => {
  const raw = document.getElementById('seekStep').value.trim();
  if (!/^\d+$/.test(raw) || !Number.isSafeInteger(Number(raw))) {
    document.getElementById('err').textContent = 'Invalid seek step: enter a non-negative integer';
    return;
  }
  act({action:'seek',step:Number(raw)});
});
document.getElementById('btnBranch').addEventListener('click', () => act({action:'branch',name:document.getElementById('branchName').value}));
document.getElementById('btnSwitch').addEventListener('click', () => {
  const name = document.getElementById('branchSelect').value;
  if (!name) return;
  act({action:'switch',name});
});
document.getElementById('btnFaultClear').addEventListener('click', () => act({action:'fault_clear'}));
document.getElementById('btnProfileReset').addEventListener('click', () => act({action:'profile_reset'}));
setActionButtonsDisabled(true);
refresh().finally(() => {
  if (inFlightActions === 0) setActionButtonsDisabled(false);
});
"#
    };
}

const INTERACTIVE_GUI_STYLE: &str = interactive_gui_style_lit!();
const INTERACTIVE_GUI_SCRIPT: &str = interactive_gui_script_lit!();

pub const INTERACTIVE_GUI_HTML: &str = concat!(
    r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8"/>
<title>UCC Stand Interactive Console</title>
<style>"#,
    interactive_gui_style_lit!(),
    r#"</style>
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
  <button id="btnLoadFixture" type="button">Load Fixture</button>
  <button id="btnPlay" type="button">Play (+5)</button>
  <button id="btnPause" type="button">Pause</button>
  <button id="btnStop" type="button">Stop</button>
  <button id="btnStep" type="button">Step</button>
  <button id="btnBack" type="button">Back</button>
  <button id="btnReplay" type="button">Replay (0)</button>
  <input id="seekStep" class="seek-input" type="number" min="0" value="0"/>
  <button id="btnSeek" type="button">Seek</button>
  <input id="branchName" class="branch-input" type="text" placeholder="branch name" maxlength="128"/>
  <button id="btnBranch" type="button">Branch</button>
  <select id="branchSelect" aria-label="Branch"></select>
  <button id="btnSwitch" type="button">Switch</button>
  <button id="btnFaultClear" type="button">Clear Faults</button>
  <button id="btnProfileReset" type="button">Reset Profiles</button>
</div>
<div id="err"></div>
<div class="grid" id="kpis"></div>
<pre id="inspector">Loading...</pre>
<script>"#,
    interactive_gui_script_lit!(),
    r#"</script>
</body>
</html>
"#,
);

struct ConnectionLimiterState {
    reserved: usize,
    accepted: usize,
}

#[derive(Clone)]
struct ConnectionLimiter {
    state: Arc<(Mutex<ConnectionLimiterState>, Condvar)>,
    max_concurrent: usize,
}

struct ConnectionSlot {
    state: Arc<(Mutex<ConnectionLimiterState>, Condvar)>,
    accepted: bool,
}

impl ConnectionLimiter {
    fn new(max_concurrent: usize) -> Self {
        Self {
            state: Arc::new((
                Mutex::new(ConnectionLimiterState {
                    reserved: 0,
                    accepted: 0,
                }),
                Condvar::new(),
            )),
            max_concurrent: max_concurrent.max(1),
        }
    }

    fn acquire(&self) -> ConnectionSlot {
        let (lock, cvar) = &*self.state;
        let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        while state.reserved >= self.max_concurrent {
            state = cvar
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        state.reserved += 1;
        ConnectionSlot {
            state: Arc::clone(&self.state),
            accepted: false,
        }
    }

    fn wait_until_idle(&self) {
        let (lock, cvar) = &*self.state;
        let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        while state.reserved > 0 || state.accepted > 0 {
            state = cvar
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    #[cfg(test)]
    fn active_count(&self) -> usize {
        let (lock, _) = &*self.state;
        lock.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .accepted
    }

    #[cfg(test)]
    fn wait_until_active_at_least(&self, target: usize, timeout: Duration) -> bool {
        let (lock, cvar) = &*self.state;
        let deadline = Instant::now() + timeout;
        let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        while state.accepted < target {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            if remaining.is_zero() {
                return false;
            }
            let (guard, wait_res) = cvar
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = guard;
            if wait_res.timed_out() && state.accepted < target {
                return false;
            }
        }
        true
    }
}

impl ConnectionSlot {
    fn mark_accepted(&mut self) {
        if self.accepted {
            return;
        }
        let (lock, _cvar) = &*self.state;
        let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        state.accepted += 1;
        self.accepted = true;
        #[cfg(test)]
        _cvar.notify_all();
    }
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.state;
        let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        state.reserved = state.reserved.saturating_sub(1);
        if self.accepted {
            state.accepted = state.accepted.saturating_sub(1);
        }
        cvar.notify_all();
    }
}

/// Bound localhost HTTP server handle for `ucc-stand-ui --mode gui-serve`.
pub struct InteractiveGuiServer {
    listener: TcpListener,
    bound_addr: SocketAddr,
    controller: Arc<Mutex<InteractiveGuiController>>,
    playback_control: PlaybackControl,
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
        let playback_control = controller.playback_control();
        Ok(Self {
            listener,
            bound_addr,
            controller: Arc::new(Mutex::new(controller)),
            playback_control,
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.bound_addr)
    }

    /// Serves a single HTTP request (useful for deterministic testing).
    pub fn serve_one(&mut self) -> io::Result<()> {
        let (stream, _) = self.listener.accept()?;
        handle_http_connection(
            stream,
            self.bound_addr,
            &self.controller,
            &self.playback_control,
        )
    }

    /// Runs the interactive HTTP server loop with bounded per-connection concurrency,
    /// isolating per-connection I/O errors so a single stalled or malformed client never
    /// blocks or crashes the server.
    pub fn serve_forever(&mut self) -> io::Result<()> {
        self.serve_loop(None, SOCKET_IO_TIMEOUT)
    }

    /// Runs the interactive HTTP server loop until `stop` is set to `true`, then waits
    /// for in-flight connections to finish before returning.
    pub fn serve_until(&mut self, stop: &AtomicBool) -> io::Result<()> {
        self.serve_loop(Some(stop), SOCKET_IO_TIMEOUT)
    }

    fn serve_loop(&self, stop: Option<&AtomicBool>, timeout: Duration) -> io::Result<()> {
        let limiter = ConnectionLimiter::new(MAX_CONCURRENT_CONNECTIONS);
        self.serve_loop_with_limiter(stop, timeout, &limiter)
    }

    fn serve_loop_with_limiter(
        &self,
        stop: Option<&AtomicBool>,
        timeout: Duration,
        limiter: &ConnectionLimiter,
    ) -> io::Result<()> {
        struct NonblockingResetGuard<'a>(&'a TcpListener);

        impl Drop for NonblockingResetGuard<'_> {
            fn drop(&mut self) {
                let _ = self.0.set_nonblocking(false);
            }
        }

        let _nonblocking_guard = if stop.is_some() {
            self.listener.set_nonblocking(true)?;
            Some(NonblockingResetGuard(&self.listener))
        } else {
            None
        };

        let mut idle_backoff_ms: u64 = 1;
        loop {
            if stop.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                limiter.wait_until_idle();
                return Ok(());
            }
            let mut slot = limiter.acquire();
            let stream = loop {
                if stop.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                    drop(slot);
                    limiter.wait_until_idle();
                    return Ok(());
                }
                match self.listener.accept() {
                    Ok((stream, _)) => {
                        idle_backoff_ms = 1;
                        break stream;
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(idle_backoff_ms));
                        idle_backoff_ms = (idle_backoff_ms * 2).min(16);
                    }
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::Interrupted
                                | io::ErrorKind::ConnectionAborted
                                | io::ErrorKind::ConnectionReset
                        ) =>
                    {
                        let _ =
                            writeln!(io::stderr(), "GUI accept transient error (ignored): {err}");
                    }
                    Err(err) => {
                        drop(slot);
                        limiter.wait_until_idle();
                        return Err(err);
                    }
                }
            };
            if stop.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                drop(stream);
                drop(slot);
                limiter.wait_until_idle();
                return Ok(());
            }
            if stop.is_some() {
                let _ = stream.set_nonblocking(false);
            }
            slot.mark_accepted();
            let controller = Arc::clone(&self.controller);
            let playback_control = self.playback_control.clone();
            let bound_addr = self.bound_addr;
            if let Err(err) = thread::Builder::new()
                .name("ucc-gui-conn".to_owned())
                .spawn(move || {
                    let _slot = slot;
                    if let Err(err) = handle_http_connection_with_timeout(
                        stream,
                        bound_addr,
                        &controller,
                        &playback_control,
                        timeout,
                    ) {
                        let _ = writeln!(io::stderr(), "GUI connection error (ignored): {err}");
                    }
                })
            {
                let _ = writeln!(io::stderr(), "GUI worker spawn error (ignored): {err}");
            }
        }
    }
}

fn read_bounded_line_into_with_deadline<'a>(
    reader: &mut BufReader<&TcpStream>,
    max_bytes: usize,
    deadline: Instant,
    buf: &'a mut Vec<u8>,
) -> io::Result<Option<&'a str>> {
    buf.clear();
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
    std::str::from_utf8(buf)
        .map(Some)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 HTTP header"))
}

fn read_bounded_line_with_deadline(
    reader: &mut BufReader<&TcpStream>,
    max_bytes: usize,
    deadline: Instant,
) -> io::Result<Option<String>> {
    let mut buf = Vec::with_capacity(128);
    read_bounded_line_into_with_deadline(reader, max_bytes, deadline, &mut buf)?;
    if buf.is_empty() {
        return Ok(None);
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 HTTP header"))
}

fn serialize_gui_state_json(state: &InteractiveGuiState) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(
        1024_usize.saturating_add(state.model.cpu_temp_series.len().saturating_mul(64)),
    );
    serde_json::to_writer(&mut out, state).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(out)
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

fn trim_http_ows(s: &str) -> &str {
    s.trim_matches(|c| c == ' ' || c == '\t')
}

fn has_forbidden_header_ctl(s: &str) -> bool {
    s.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7F)
}

fn format_host_ip(ip: std::net::IpAddr) -> String {
    match ip {
        std::net::IpAddr::V4(v4) => v4.to_string(),
        std::net::IpAddr::V6(v6) => format!("[{v6}]"),
    }
}

fn is_allowed_host(host: &str, bound_addr: SocketAddr) -> bool {
    let port = bound_addr.port();
    let host_lc = trim_http_ows(host).to_ascii_lowercase();
    if (bound_addr.ip().is_loopback() && host_lc == bound_addr.to_string())
        || host_lc == format!("127.0.0.1:{port}")
        || host_lc == format!("localhost:{port}")
        || host_lc == format!("[::1]:{port}")
    {
        return true;
    }
    if port == 80 {
        return (bound_addr.ip().is_loopback() && host_lc == format_host_ip(bound_addr.ip()))
            || host_lc == "127.0.0.1"
            || host_lc == "localhost"
            || host_lc == "[::1]";
    }
    false
}

fn is_allowed_origin(origin: &str, host: &str, bound_addr: SocketAddr) -> bool {
    if !is_allowed_host(host, bound_addr) {
        return false;
    }
    let host_lc = trim_http_ows(host).to_ascii_lowercase();
    let origin_lc = trim_http_ows(origin).to_ascii_lowercase();
    let Some(origin_rest) = origin_lc.strip_prefix("http://") else {
        return false;
    };
    let (host_norm, origin_host) = if bound_addr.port() == 80 {
        (
            host_lc.strip_suffix(":80").unwrap_or(&host_lc),
            origin_rest.strip_suffix(":80").unwrap_or(origin_rest),
        )
    } else {
        (host_lc.as_str(), origin_rest)
    };
    origin_host == host_norm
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
        Some(rem) if !rem.is_zero() => stream.set_read_timeout(Some(rem)).is_ok(),
        _ => false,
    }
}

/// Performs an RFC 9112 §9.6 graceful half-close (`Shutdown::Write`) followed by a short
/// bounded drain so unread request bytes do not trigger a TCP `RST` when dropping `stream`.
fn graceful_close_stream(mut stream: &TcpStream) {
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let deadline = Instant::now() + GRACEFUL_CLOSE_DRAIN_TIMEOUT;
    let mut scratch = [0u8; 512];
    let mut drained = 0usize;
    while drained < GRACEFUL_CLOSE_DRAIN_BYTES {
        let Some(rem) = deadline
            .checked_duration_since(Instant::now())
            .filter(|rem| !rem.is_zero())
        else {
            break;
        };
        if stream.set_read_timeout(Some(rem)).is_err() {
            break;
        }
        let max_read = scratch.len().min(GRACEFUL_CLOSE_DRAIN_BYTES - drained);
        match stream.read(&mut scratch[..max_read]) {
            Ok(0) => break,
            Ok(n) => drained += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

fn handle_http_connection(
    stream: TcpStream,
    bound_addr: SocketAddr,
    controller: &Mutex<InteractiveGuiController>,
    playback_control: &PlaybackControl,
) -> io::Result<()> {
    handle_http_connection_with_timeout(
        stream,
        bound_addr,
        controller,
        playback_control,
        SOCKET_IO_TIMEOUT,
    )
}

fn handle_http_connection_with_timeout(
    stream: TcpStream,
    bound_addr: SocketAddr,
    controller: &Mutex<InteractiveGuiController>,
    playback_control: &PlaybackControl,
    timeout: Duration,
) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    let write_resp = |status: &str, content_type: &str, body: &[u8]| {
        let res = write_http_response_with_deadline(
            &stream,
            status,
            content_type,
            body,
            Instant::now() + timeout,
        );
        if res.is_ok() {
            graceful_close_stream(&stream);
        }
        res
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
    let mut has_expect = false;
    let mut header_count = 0usize;
    let mut header_buf = Vec::with_capacity(256);

    loop {
        let remaining = MAX_HTTP_HEAD_BYTES.saturating_sub(total_head_bytes);
        if remaining == 0 {
            return write_resp(
                "431 Request Header Fields Too Large",
                "application/json",
                br#"{"error":"request headers exceed limit"}"#,
            );
        }
        let header = match read_bounded_line_into_with_deadline(
            &mut reader,
            remaining,
            deadline,
            &mut header_buf,
        ) {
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
            .unwrap_or(header);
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
        if has_forbidden_header_ctl(val) {
            return write_resp(
                "400 Bad Request",
                "application/json",
                br#"{"error":"invalid control character in header value"}"#,
            );
        }
        let val_trimmed = trim_http_ows(val);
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
            if val_trimmed.is_empty() || !val_trimmed.bytes().all(|b| b.is_ascii_digit()) {
                return write_resp(
                    "400 Bad Request",
                    "application/json",
                    br#"{"error":"invalid Content-Length header"}"#,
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
        } else if name.eq_ignore_ascii_case("expect") {
            has_expect = true;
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
        if !is_allowed_origin(origin, host, bound_addr) {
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
    if has_expect {
        return write_resp(
            "417 Expectation Failed",
            "application/json",
            br#"{"error":"Expect header is not supported"}"#,
        );
    }

    match (method, path) {
        ("GET", "/") => write_resp(
            "200 OK",
            "text/html; charset=utf-8",
            INTERACTIVE_GUI_HTML.as_bytes(),
        ),
        ("GET", "/api/state") => {
            let state = {
                let guard = controller
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.snapshot()
            };
            let body = serialize_gui_state_json(&state)?;
            write_resp("200 OK", "application/json", &body)
        }
        ("POST", "/api/action") => {
            let ct_ok = content_type
                .as_deref()
                .and_then(|ct| ct.split(';').next())
                .map(trim_http_ows)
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
                Ok(req) => {
                    match &req {
                        GuiActionRequest::Pause => playback_control.pause(),
                        GuiActionRequest::Stop => playback_control.stop(),
                        _ => {}
                    }
                    let apply_res = {
                        let mut guard = controller
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        guard
                            .apply(req)
                            .map_err(|err| (err, guard.operation_status(), guard.state_rev()))
                    };
                    match apply_res {
                        Ok(state) => {
                            let out = serialize_gui_state_json(&state)?;
                            write_resp("200 OK", "application/json", &out)
                        }
                        Err((err, err_status, state_rev)) => {
                            let out = serde_json::to_vec(&serde_json::json!({
                                "error": err.to_string(),
                                "state_rev": state_rev,
                                "playing": err_status.playing,
                                "operation_status": err_status
                            }))
                            .map_err(|e| io::Error::other(e.to_string()))?;
                            write_resp("400 Bad Request", "application/json", &out)
                        }
                    }
                }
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

trait DeadlineWriter: Write {
    fn set_deadline_write_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()>;
}

impl DeadlineWriter for &TcpStream {
    fn set_deadline_write_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.set_write_timeout(timeout)
    }
}

fn write_all_with_deadline<W: DeadlineWriter>(
    stream: &mut W,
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
        stream.set_deadline_write_timeout(Some(rem))?;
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

fn write_vectored_all_with_deadline<W: DeadlineWriter>(
    stream: &mut W,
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
        stream.set_deadline_write_timeout(Some(rem))?;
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

fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (dst, &word) in w.iter_mut().zip(chunk.as_chunks::<4>().0) {
            *dst = u32::from_be_bytes(word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for (&k, &word) in K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k)
                .wrapping_add(word);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (dst, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(h.iter()) {
        *dst = word.to_be_bytes();
    }
    out
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0, u32::from);
        let b2 = chunk.get(2).copied().map_or(0, u32::from);
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
fn extract_inline_tag_body<'a>(html: &'a str, start_tag: &str, end_tag: &str) -> &'a str {
    let start = html
        .find(start_tag)
        .unwrap_or_else(|| panic!("INTERACTIVE_GUI_HTML must contain {start_tag}"))
        + start_tag.len();
    let rest = &html[start..];
    let end = rest
        .find(end_tag)
        .unwrap_or_else(|| panic!("INTERACTIVE_GUI_HTML must contain {end_tag}"));
    &rest[..end]
}

#[cfg(test)]
fn extract_inline_script_body(html: &str) -> &str {
    extract_inline_tag_body(html, "<script>", "</script>")
}

#[cfg(test)]
fn extract_inline_style_body(html: &str) -> &str {
    extract_inline_tag_body(html, "<style>", "</style>")
}

fn inline_script_csp_hash() -> &'static str {
    static HASH: OnceLock<String> = OnceLock::new();
    HASH.get_or_init(|| {
        let digest = sha256(INTERACTIVE_GUI_SCRIPT.as_bytes());
        format!("'sha256-{}'", base64_encode(&digest))
    })
}

fn inline_style_csp_hash() -> &'static str {
    static HASH: OnceLock<String> = OnceLock::new();
    HASH.get_or_init(|| {
        let digest = sha256(INTERACTIVE_GUI_STYLE.as_bytes());
        format!("'sha256-{}'", base64_encode(&digest))
    })
}

fn content_security_policy_header() -> &'static str {
    static CSP: OnceLock<String> = OnceLock::new();
    CSP.get_or_init(|| {
        format!(
            "default-src 'none'; script-src {}; style-src {}; connect-src 'self'; base-uri 'none'; object-src 'none'; form-action 'none'; frame-ancestors 'none'",
            inline_script_csp_hash(),
            inline_style_csp_hash()
        )
    })
}

fn write_http_response_with_deadline<W: DeadlineWriter>(
    mut stream: W,
    status: &str,
    content_type: &str,
    body: &[u8],
    deadline: Instant,
) -> io::Result<()> {
    let mut head_buf = [0u8; 1024];
    let mut cur = io::Cursor::new(&mut head_buf[..]);
    let csp = content_security_policy_header();
    write!(
        cur,
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nX-Frame-Options: DENY\r\nX-Content-Type-Options: nosniff\r\nCross-Origin-Resource-Policy: same-origin\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: {csp}\r\n\r\n",
        body.len()
    )?;
    let head_len = cur.position() as usize;
    if head_len + body.len() <= head_buf.len() {
        head_buf[head_len..head_len + body.len()].copy_from_slice(body);
        write_all_with_deadline(&mut stream, &head_buf[..head_len + body.len()], deadline)?;
    } else {
        write_vectored_all_with_deadline(&mut stream, &head_buf[..head_len], body, deadline)?;
    }
    // All response bytes have already been written to the stream.
    stream.flush()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    struct TestServerGuard {
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        limiter: ConnectionLimiter,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl TestServerGuard {
        fn spawn(server: InteractiveGuiServer) -> Self {
            let addr = server.local_addr().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = Arc::clone(&stop);
            let limiter = ConnectionLimiter::new(MAX_CONCURRENT_CONNECTIONS);
            let limiter_bg = limiter.clone();
            let handle = thread::spawn(move || {
                let _ =
                    server.serve_loop_with_limiter(Some(&stop_bg), SOCKET_IO_TIMEOUT, &limiter_bg);
            });
            Self {
                addr,
                stop,
                limiter,
                handle: Some(handle),
            }
        }

        fn spawn_with_timeout(
            listener: TcpListener,
            ctrl: InteractiveGuiController,
            timeout: Duration,
        ) -> Self {
            let addr = listener.local_addr().unwrap();
            let playback_control = ctrl.playback_control();
            let server = InteractiveGuiServer {
                listener,
                bound_addr: addr,
                controller: Arc::new(Mutex::new(ctrl)),
                playback_control,
            };
            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = Arc::clone(&stop);
            let limiter = ConnectionLimiter::new(MAX_CONCURRENT_CONNECTIONS);
            let limiter_bg = limiter.clone();
            let handle = thread::spawn(move || {
                let _ = server.serve_loop_with_limiter(Some(&stop_bg), timeout, &limiter_bg);
            });
            Self {
                addr,
                stop,
                limiter,
                handle: Some(handle),
            }
        }

        fn addr(&self) -> SocketAddr {
            self.addr
        }

        fn limiter(&self) -> &ConnectionLimiter {
            &self.limiter
        }
    }

    impl Drop for TestServerGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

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
        let server = InteractiveGuiServer::bind("127.0.0.1:0".parse().unwrap(), ctrl).unwrap();
        let guard = TestServerGuard::spawn(server);
        let addr = guard.addr();

        // 1. GET / serves interactive HTML with security headers and zero innerHTML
        let (h1, b1) = http_request(
            addr,
            &format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n", addr.port()),
        );
        assert!(h1.starts_with("HTTP/1.1 200 OK"));
        assert!(h1.contains("X-Frame-Options: DENY"));
        assert!(h1.contains("X-Content-Type-Options: nosniff"));
        assert!(h1.contains("Cross-Origin-Resource-Policy: same-origin"));
        assert!(h1.contains("Referrer-Policy: no-referrer"));
        assert!(h1.contains(&format!(
            "Content-Security-Policy: {}",
            content_security_policy_header()
        )));
        assert!(h1.contains("form-action 'none'"));
        assert!(!h1.contains("form-action 'self'"));
        assert!(!h1.contains("'unsafe-inline'"));
        assert!(h1.contains("script-src 'sha256-"));
        assert!(h1.contains("style-src 'sha256-"));
        assert!(b1.contains("UCC Simulation Stand — Interactive Console"));
        assert!(!b1.contains("innerHTML"));
        assert!(!b1.contains("onclick="));
        assert!(!b1.contains("style="));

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
        assert!(!st3.playing);
        assert_eq!(st3.operation_status.phase, PlaybackPhase::Completed);
        assert_eq!(st3.operation_status.last_completed_steps, 4);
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
    }

    #[test]
    fn gui_server_refuses_non_loopback_bind() {
        let ctrl = InteractiveGuiController::new(StandFixturePreset::ModeABaseline);
        let res = InteractiveGuiServer::bind("0.0.0.0:0".parse().unwrap(), ctrl);
        assert!(res.is_err());
    }

    #[test]
    fn gui_server_returns_408_on_slow_drip_head_and_body() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ctrl = InteractiveGuiController::new(StandFixturePreset::ModeABaseline);
        let guard = TestServerGuard::spawn_with_timeout(listener, ctrl, Duration::from_millis(160));
        let addr = guard.addr();

        // 1. Real slow-drip request-line (1 byte every 60ms < 160ms timeout) MUST still hit
        // the overall 160ms deadline well before the 1800ms drip stream finishes.
        let mut s1 = TcpStream::connect(addr).unwrap();
        s1.set_nodelay(true).unwrap();
        s1.set_read_timeout(Some(SOCKET_IO_TIMEOUT)).unwrap();
        s1.write_all(b"GET /api/state?p=").unwrap();
        s1.flush().unwrap();
        let mut w1 = s1.try_clone().unwrap();
        let stop1 = Arc::new(AtomicBool::new(false));
        let stop1_w = Arc::clone(&stop1);
        let chunks1 = Arc::new(AtomicUsize::new(0));
        let chunks1_w = Arc::clone(&chunks1);
        let t1 = Instant::now();
        let writer1 = thread::spawn(move || {
            for _ in 0..30 {
                if stop1_w.load(Ordering::Relaxed) {
                    break;
                }
                thread::sleep(Duration::from_millis(60));
                if w1.write_all(b"a").is_err() || w1.flush().is_err() {
                    break;
                }
                chunks1_w.fetch_add(1, Ordering::Relaxed);
            }
        });
        let mut r1 = String::new();
        let _ = s1.read_to_string(&mut r1);
        let elapsed1 = t1.elapsed();
        stop1.store(true, Ordering::Relaxed);
        writer1.join().unwrap();
        let chunks_written1 = chunks1.load(Ordering::Relaxed);
        assert!(
            r1.starts_with("HTTP/1.1 408 Request Timeout"),
            "expected 408 for slow-drip head, got: {r1:?}"
        );
        assert!(
            chunks_written1 < 20,
            "slow-drip head was not terminated before drip loop completed: chunks_written={chunks_written1}"
        );
        assert!(
            elapsed1 < Duration::from_secs(3),
            "slow-drip head bypassed overall deadline: elapsed={elapsed1:?}"
        );

        // 2. Real slow-drip POST body (1 byte every 60ms < 160ms timeout) MUST hit 408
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
        let chunks2 = Arc::new(AtomicUsize::new(0));
        let chunks2_w = Arc::clone(&chunks2);
        let t2 = Instant::now();
        let writer2 = thread::spawn(move || {
            for _ in 0..28 {
                if stop2_w.load(Ordering::Relaxed) {
                    break;
                }
                thread::sleep(Duration::from_millis(60));
                if w2.write_all(b" ").is_err() || w2.flush().is_err() {
                    break;
                }
                chunks2_w.fetch_add(1, Ordering::Relaxed);
            }
        });
        let mut r2 = String::new();
        let _ = s2.read_to_string(&mut r2);
        let elapsed2 = t2.elapsed();
        stop2.store(true, Ordering::Relaxed);
        writer2.join().unwrap();
        let chunks_written2 = chunks2.load(Ordering::Relaxed);
        assert!(
            r2.starts_with("HTTP/1.1 408 Request Timeout"),
            "expected 408 for slow-drip body, got: {r2:?}"
        );
        assert!(
            chunks_written2 < 20,
            "slow-drip body was not terminated before drip loop completed: chunks_written={chunks_written2}"
        );
        assert!(
            elapsed2 < Duration::from_secs(3),
            "slow-drip body bypassed overall deadline: elapsed={elapsed2:?}"
        );
    }

    #[test]
    fn write_http_response_enforces_cumulative_write_deadline() {
        // Deterministic stalled/slow-drip writer so cumulative deadline enforcement
        // is verified identically on Linux, Windows MSVC, and macOS without relying
        // on OS-dependent loopback socket buffer backpressure (Issue #84).
        struct SlowDripWriter {
            chunk_cap: usize,
            per_write_delay: Duration,
            timeouts_seen: Vec<Duration>,
            bytes_written: usize,
        }

        impl Write for SlowDripWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                let last_timeout = self.timeouts_seen.last().copied().unwrap_or(Duration::ZERO);
                if last_timeout < self.per_write_delay {
                    thread::sleep(last_timeout);
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "simulated socket write timeout",
                    ));
                }
                thread::sleep(self.per_write_delay);
                let n = buf.len().min(self.chunk_cap);
                self.bytes_written += n;
                Ok(n)
            }

            fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
                let total: usize = bufs.iter().map(|s| s.len()).sum();
                let last_timeout = self.timeouts_seen.last().copied().unwrap_or(Duration::ZERO);
                if last_timeout < self.per_write_delay {
                    thread::sleep(last_timeout);
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "simulated vectored write timeout",
                    ));
                }
                thread::sleep(self.per_write_delay);
                let n = total.min(self.chunk_cap);
                self.bytes_written += n;
                Ok(n)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        impl DeadlineWriter for &mut SlowDripWriter {
            fn set_deadline_write_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
                if let Some(dur) = timeout {
                    self.timeouts_seen.push(dur);
                }
                Ok(())
            }
        }

        // 1) Large body exercises write_vectored_all_with_deadline with slow partial progress.
        let mut writer = SlowDripWriter {
            chunk_cap: 64,
            per_write_delay: Duration::from_millis(25),
            timeouts_seen: Vec::new(),
            bytes_written: 0,
        };
        let large_body = vec![b'x'; 4096];
        let started = Instant::now();
        let deadline = started + Duration::from_millis(120);
        let err = write_http_response_with_deadline(
            &mut writer,
            "200 OK",
            "application/octet-stream",
            &large_body,
            deadline,
        )
        .expect_err("slow-drip vectored write must trigger cumulative write deadline");
        let elapsed = started.elapsed();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(
            writer.timeouts_seen.len() >= 2,
            "expected multiple partial writes before deadline, saw {:?}",
            writer.timeouts_seen
        );
        assert!(
            writer.timeouts_seen.last() < writer.timeouts_seen.first(),
            "per-write timeout must shrink toward the cumulative deadline: {:?}",
            writer.timeouts_seen
        );
        assert!(
            writer.bytes_written < large_body.len(),
            "write deadline did not stop before full payload: bytes_written={}",
            writer.bytes_written
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "write deadline took too long: {elapsed:?}"
        );

        // 2) Small body exercises write_all_with_deadline with slow partial progress.
        let mut small_writer = SlowDripWriter {
            chunk_cap: 16,
            per_write_delay: Duration::from_millis(20),
            timeouts_seen: Vec::new(),
            bytes_written: 0,
        };
        let small_started = Instant::now();
        let small_err = write_http_response_with_deadline(
            &mut small_writer,
            "200 OK",
            "text/plain",
            b"ok",
            small_started + Duration::from_millis(160),
        )
        .expect_err("slow-drip single-buffer write must trigger cumulative write deadline");
        assert_eq!(small_err.kind(), io::ErrorKind::TimedOut);
        assert!(small_writer.timeouts_seen.len() >= 2);
    }

    #[test]
    fn interactive_gui_html_strips_bidi_exposes_branch_switch_and_uses_max_step_index() {
        assert!(!INTERACTIVE_GUI_HTML.contains("innerHTML"));
        assert!(!INTERACTIVE_GUI_HTML.contains("onclick="));
        assert!(INTERACTIVE_GUI_HTML.contains("addEventListener('click'"));
        assert!(INTERACTIVE_GUI_HTML.contains("function stripBidi"));
        assert!(
            INTERACTIVE_GUI_HTML.contains("\\u061C\\u200E\\u200F\\u202A-\\u202E\\u2066-\\u2069")
        );
        assert!(INTERACTIVE_GUI_HTML.contains("stripBidi(JSON.stringify(state.model, null, 2))"));
        assert!(INTERACTIVE_GUI_HTML.contains("Math.max(0, insp.total_steps - 1)"));
        assert!(INTERACTIVE_GUI_HTML.contains("action:'branch'"));
        assert!(INTERACTIVE_GUI_HTML.contains("action:'switch'"));
        assert!(INTERACTIVE_GUI_HTML.contains("Refresh failed"));
        assert!(INTERACTIVE_GUI_HTML.contains("Action failed"));
        assert!(INTERACTIVE_GUI_HTML.contains("catch (e)"));
        assert!(INTERACTIVE_GUI_HTML
            .contains("const raw = document.getElementById('seekStep').value.trim();"));
        assert!(INTERACTIVE_GUI_HTML
            .contains("if (!/^\\d+$/.test(raw) || !Number.isSafeInteger(Number(raw)))"));
        assert!(INTERACTIVE_GUI_HTML.contains("Invalid seek step: enter a non-negative integer"));
        assert!(!INTERACTIVE_GUI_HTML.contains("||0"));
    }

    #[test]
    fn controller_play_prechecks_frame_limit_atomically_and_resets_playing_on_error() {
        let session = StandSession::new(1, "mode-a-baseline").with_limits(4, 4);
        let mut ctrl = InteractiveGuiController::from_session(session);
        let st = ctrl.apply(GuiActionRequest::Play { steps: 2 }).unwrap();
        assert!(!st.playing);
        assert_eq!(st.operation_status.phase, PlaybackPhase::Completed);
        assert_eq!(st.operation_status.last_completed_steps, 2);
        assert_eq!(st.model.inspector.current_step, 2);
        assert_eq!(st.model.inspector.total_steps, 3);

        // Requesting 3 more steps would require 6 frames (> limit 4): must fail without partial mutation
        // and transition operation_status to Failed with playing=false.
        let err = ctrl.apply(GuiActionRequest::Play { steps: 3 }).unwrap_err();
        assert!(matches!(
            err,
            StandUiError::FrameLimitExceeded { max_frames: 4, .. }
        ));
        let after = ctrl.snapshot();
        assert!(!after.playing, "error in apply must keep playing=false");
        assert_eq!(after.operation_status.phase, PlaybackPhase::Failed);
        assert_eq!(
            after.model.inspector.current_step, 2,
            "failed Play must not partially advance cursor"
        );
        assert_eq!(
            after.model.inspector.total_steps, 3,
            "failed Play must not partially append frames"
        );

        // Verify any other error also transitions operation_status to Failed with playing=false.
        let st2 = ctrl.apply(GuiActionRequest::Play { steps: 1 }).unwrap();
        assert!(!st2.playing);
        assert_eq!(st2.operation_status.phase, PlaybackPhase::Completed);
        assert!(ctrl
            .apply(GuiActionRequest::Switch {
                name: "nonexistent".to_string()
            })
            .is_err());
        assert!(!ctrl.snapshot().playing);
        assert_eq!(
            ctrl.snapshot().operation_status.phase,
            PlaybackPhase::Failed
        );

        // Play with steps == 0 is rejected and transitions operation_status to Failed.
        let mut ctrl2 = InteractiveGuiController::new(StandFixturePreset::ModeABaseline);
        let st_ok = ctrl2.apply(GuiActionRequest::Play { steps: 1 }).unwrap();
        assert!(!st_ok.playing);
        assert_eq!(st_ok.operation_status.phase, PlaybackPhase::Completed);
        assert!(matches!(
            ctrl2.apply(GuiActionRequest::Play { steps: 0 }),
            Err(StandUiError::InvalidActionParameter(_))
        ));
        assert!(!ctrl2.snapshot().playing);
        assert_eq!(
            ctrl2.snapshot().operation_status.phase,
            PlaybackPhase::Failed
        );
    }

    #[test]
    fn controller_from_session_synchronizes_custom_seed_and_preset_display() {
        let custom =
            InteractiveGuiController::from_session(StandSession::new(999, "stand-cli-session"));
        let st_custom = custom.snapshot();
        assert!(st_custom.custom_session);
        assert_eq!(st_custom.seed, 999);

        let preset = InteractiveGuiController::from_session(StandSession::new(
            StandFixturePreset::ModeBContention.seed(),
            StandFixturePreset::ModeBContention.label(),
        ));
        let st_preset = preset.snapshot();
        assert!(!st_preset.custom_session);
        assert_eq!(st_preset.fixture, StandFixturePreset::ModeBContention);
        assert_eq!(st_preset.seed, 42);
    }

    #[test]
    fn is_allowed_host_only_permits_portless_loopback_on_port_80() {
        let non80: SocketAddr = "127.0.0.1:8787".parse().unwrap();
        assert!(is_allowed_host("127.0.0.1:8787", non80));
        assert!(is_allowed_host("localhost:8787", non80));
        assert!(is_allowed_host("[::1]:8787", non80));
        assert!(!is_allowed_host("127.0.0.1", non80));
        assert!(!is_allowed_host("localhost", non80));
        assert!(!is_allowed_host("[::1]", non80));
        assert!(!is_allowed_host("127.0.0.1:8080", non80));

        let port80: SocketAddr = "127.0.0.1:80".parse().unwrap();
        assert!(is_allowed_host("127.0.0.1:80", port80));
        assert!(is_allowed_host("localhost:80", port80));
        assert!(is_allowed_host("[::1]:80", port80));
        assert!(is_allowed_host("127.0.0.1", port80));
        assert!(is_allowed_host("localhost", port80));
        assert!(is_allowed_host("[::1]", port80));
        assert!(!is_allowed_host("evil.example", port80));
    }

    #[test]
    fn is_allowed_host_and_origin_permit_arbitrary_loopback_bound_addr() {
        let non80: SocketAddr = "127.0.0.2:8787".parse().unwrap();
        assert!(is_allowed_host("127.0.0.2:8787", non80));
        assert!(!is_allowed_host("127.0.0.2", non80));
        assert!(!is_allowed_host("127.0.0.3:8787", non80));
        assert!(is_allowed_origin(
            "http://127.0.0.2:8787",
            "127.0.0.2:8787",
            non80
        ));
        assert!(!is_allowed_origin(
            "http://127.0.0.2",
            "127.0.0.2:8787",
            non80
        ));
        assert!(!is_allowed_origin(
            "http://127.0.0.3:8787",
            "127.0.0.2:8787",
            non80
        ));
        assert!(!is_allowed_origin(
            "http://127.0.0.3:8787",
            "127.0.0.3:8787",
            non80
        ));

        let port80: SocketAddr = "127.0.0.2:80".parse().unwrap();
        assert!(is_allowed_host("127.0.0.2:80", port80));
        assert!(is_allowed_host("127.0.0.2", port80));
        assert!(!is_allowed_host("127.0.0.3", port80));
        assert!(is_allowed_origin(
            "http://127.0.0.2:80",
            "127.0.0.2:80",
            port80
        ));
        assert!(is_allowed_origin("http://127.0.0.2", "127.0.0.2", port80));
        assert!(!is_allowed_origin("http://127.0.0.3", "127.0.0.2", port80));
        assert!(!is_allowed_origin("http://127.0.0.3", "127.0.0.3", port80));

        let v6_port80: SocketAddr = "[::1]:80".parse().unwrap();
        assert!(is_allowed_host("[::1]", v6_port80));
        assert!(is_allowed_host("[::1]:80", v6_port80));
        assert!(!is_allowed_host("::1", v6_port80));
        assert!(is_allowed_origin("http://[::1]", "[::1]", v6_port80));
        assert!(is_allowed_origin("http://[::1]:80", "[::1]:80", v6_port80));
        assert!(!is_allowed_origin("http://::1", "[::1]", v6_port80));
    }

    #[test]
    fn gui_server_handles_branch_switch_play_zero_and_strict_http_errors() {
        let ctrl = InteractiveGuiController::new(StandFixturePreset::ModeABaseline);
        let server = InteractiveGuiServer::bind("127.0.0.1:0".parse().unwrap(), ctrl).unwrap();
        let guard = TestServerGuard::spawn(server);
        let addr = guard.addr();
        let port = addr.port();

        // 1. Create branch and switch back to main
        let payload = r#"{"action":"branch","name":"exp1"}"#;
        let (h_br, b_br) = http_request(
            addr,
            &format!(
                "POST /api/action HTTP/1.1\r\nHost: \t 127.0.0.1:{port} \t\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
                payload.len()
            ),
        );
        assert!(h_br.starts_with("HTTP/1.1 200 OK"), "got: {h_br}");
        let st_br: InteractiveGuiState = serde_json::from_str(&b_br).unwrap();
        assert_eq!(st_br.model.inspector.active_branch, "exp1");

        let payload = r#"{"action":"switch","name":"main"}"#;
        let (h_sw, b_sw) = http_request(
            addr,
            &format!(
                "POST /api/action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
                payload.len()
            ),
        );
        assert!(h_sw.starts_with("HTTP/1.1 200 OK"), "got: {h_sw}");
        let st_sw: InteractiveGuiState = serde_json::from_str(&b_sw).unwrap();
        assert_eq!(st_sw.model.inspector.active_branch, "main");

        // 2. Play with steps=0 returns 400 Bad Request
        let payload = r#"{"action":"play","steps":0}"#;
        let (h_p0, _) = http_request(
            addr,
            &format!(
                "POST /api/action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
                payload.len()
            ),
        );
        assert!(h_p0.starts_with("HTTP/1.1 400 Bad Request"), "got: {h_p0}");

        // 3. Portless Host on non-80 port rejected with 403 Forbidden
        let (h_host, _) = http_request(addr, "GET /api/state HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(
            h_host.starts_with("HTTP/1.1 403 Forbidden"),
            "got: {h_host}"
        );

        // 4. Control character in header value rejected with 400 Bad Request
        let (h_ctl, _) = http_request(
            addr,
            &format!("GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Test: a\x0bb\r\n\r\n"),
        );
        assert!(
            h_ctl.starts_with("HTTP/1.1 400 Bad Request"),
            "got: {h_ctl}"
        );

        // 5. Non-digit Content-Length (+2) rejected with 400 Bad Request
        let (h_cl, _) = http_request(
            addr,
            &format!("POST /api/action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: +2\r\n\r\n{{}}"),
        );
        assert!(h_cl.starts_with("HTTP/1.1 400 Bad Request"), "got: {h_cl}");

        // 6. 413 Payload Too Large
        let (h_413, _) = http_request(
            addr,
            &format!(
                "POST /api/action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                MAX_HTTP_BODY_BYTES + 1
            ),
        );
        assert!(
            h_413.starts_with("HTTP/1.1 413 Payload Too Large"),
            "got: {h_413}"
        );

        // 7. 431 Request Header Fields Too Large (> MAX_HTTP_HEADERS)
        let mut many_headers = format!("GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n");
        for idx in 0..MAX_HTTP_HEADERS {
            many_headers.push_str(&format!("X-H-{idx}: 1\r\n"));
        }
        many_headers.push_str("\r\n");
        let (h_431, _) = http_request(addr, &many_headers);
        assert!(
            h_431.starts_with("HTTP/1.1 431 Request Header Fields Too Large"),
            "got: {h_431}"
        );

        // 8. 501 Not Implemented on Transfer-Encoding
        let (h_501, _) = http_request(
            addr,
            &format!("POST /api/action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nTransfer-Encoding: chunked\r\n\r\n"),
        );
        assert!(
            h_501.starts_with("HTTP/1.1 501 Not Implemented"),
            "got: {h_501}"
        );

        // 9. Duplicate Host, Content-Length, and Origin rejected with 400 Bad Request
        let (h_dup_host, _) = http_request(
            addr,
            &format!("GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert!(
            h_dup_host.starts_with("HTTP/1.1 400 Bad Request"),
            "got: {h_dup_host}"
        );

        let (h_dup_cl, _) = http_request(
            addr,
            &format!("POST /api/action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nContent-Length: 2\r\n\r\n{{}}"),
        );
        assert!(
            h_dup_cl.starts_with("HTTP/1.1 400 Bad Request"),
            "got: {h_dup_cl}"
        );

        let (h_dup_orig, _) = http_request(
            addr,
            &format!("GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\n\r\n"),
        );
        assert!(
            h_dup_orig.starts_with("HTTP/1.1 400 Bad Request"),
            "got: {h_dup_orig}"
        );
    }

    #[test]
    fn gui_server_enforces_sec_fetch_site_missing_host_and_duplicate_headers() {
        let ctrl = InteractiveGuiController::new(StandFixturePreset::ModeABaseline);
        let server = InteractiveGuiServer::bind("127.0.0.1:0".parse().unwrap(), ctrl).unwrap();
        let guard = TestServerGuard::spawn(server);
        let addr = guard.addr();
        let port = addr.port();

        // Missing Host header rejected with 400 Bad Request
        let (h_no_host, _) = http_request(addr, "GET /api/state HTTP/1.1\r\n\r\n");
        assert!(
            h_no_host.starts_with("HTTP/1.1 400 Bad Request"),
            "expected 400 for missing Host, got: {h_no_host}"
        );

        // Sec-Fetch-Site: cross-site and same-site rejected with 403 Forbidden
        for forbidden_sfs in ["cross-site", "same-site"] {
            let (h_sfs, _) = http_request(
                addr,
                &format!(
                    "GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nSec-Fetch-Site: {forbidden_sfs}\r\n\r\n"
                ),
            );
            assert!(
                h_sfs.starts_with("HTTP/1.1 403 Forbidden"),
                "expected 403 for Sec-Fetch-Site `{forbidden_sfs}`, got: {h_sfs}"
            );
        }

        // Sec-Fetch-Site: same-origin and none permitted with 200 OK
        for allowed_sfs in ["same-origin", "none"] {
            let (h_sfs, _) = http_request(
                addr,
                &format!(
                    "GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nSec-Fetch-Site: {allowed_sfs}\r\n\r\n"
                ),
            );
            assert!(
                h_sfs.starts_with("HTTP/1.1 200 OK"),
                "expected 200 for Sec-Fetch-Site `{allowed_sfs}`, got: {h_sfs}"
            );
        }

        // Duplicate Sec-Fetch-Site rejected with 400 Bad Request
        let (h_dup_sfs, _) = http_request(
            addr,
            &format!(
                "GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nSec-Fetch-Site: same-origin\r\nSec-Fetch-Site: same-origin\r\n\r\n"
            ),
        );
        assert!(
            h_dup_sfs.starts_with("HTTP/1.1 400 Bad Request"),
            "expected 400 for duplicate Sec-Fetch-Site, got: {h_dup_sfs}"
        );

        // Duplicate Content-Type rejected with 400 Bad Request
        let payload = r#"{"action":"step"}"#;
        let (h_dup_ct, _) = http_request(
            addr,
            &format!(
                "POST /api/action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
                payload.len()
            ),
        );
        assert!(
            h_dup_ct.starts_with("HTTP/1.1 400 Bad Request"),
            "expected 400 for duplicate Content-Type, got: {h_dup_ct}"
        );
    }

    #[test]
    fn gui_server_stalled_client_does_not_block_parallel_state_requests() {
        let ctrl = InteractiveGuiController::new(StandFixturePreset::ModeABaseline);
        let server = InteractiveGuiServer::bind("127.0.0.1:0".parse().unwrap(), ctrl).unwrap();
        let guard = TestServerGuard::spawn(server);
        let addr = guard.addr();
        let port = addr.port();

        // Hold an incomplete HTTP request open so the worker blocks on socket I/O.
        let mut slow = TcpStream::connect(addr).unwrap();
        slow.write_all(b"GET /api/state HTTP/1.1\r\n").unwrap();
        slow.flush().unwrap();

        // A parallel GET /api/state on a separate connection must complete immediately without
        // waiting for the stalled client's 5-second socket timeout.
        let started = Instant::now();
        let (head, body) = http_request(
            addr,
            &format!("GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        let elapsed = started.elapsed();

        let _ = slow.shutdown(std::net::Shutdown::Both);
        drop(slow);

        assert!(head.starts_with("HTTP/1.1 200 OK"), "got: {head}");
        let state: InteractiveGuiState = serde_json::from_str(&body).unwrap();
        assert_eq!(state.model.inspector.current_step, 0);
        assert!(
            elapsed < Duration::from_secs(4),
            "parallel GET /api/state was blocked by stalled client: elapsed={elapsed:?}"
        );
    }

    #[test]
    fn controller_select_fixture_preserves_session_limits_and_step_dt_ns() {
        let session = StandSession::new(999, "custom-limits")
            .with_limits(3, 2)
            .with_step_dt_ns(123_456_789);
        assert_eq!(session.max_frames_per_branch(), 3);
        assert_eq!(session.max_branches(), 2);
        assert_eq!(session.step_dt_ns(), 123_456_789);

        let mut ctrl = InteractiveGuiController::from_session(session);
        let st = ctrl
            .apply(GuiActionRequest::SelectFixture {
                fixture: StandFixturePreset::ModeBContention,
            })
            .unwrap();
        assert_eq!(st.fixture, StandFixturePreset::ModeBContention);
        assert!(!st.custom_session);

        // Step duration must remain 123_456_789 ns after SelectFixture.
        let st_step = ctrl.apply(GuiActionRequest::Step).unwrap();
        assert_eq!(st_step.model.inspector.awake_ns, 123_456_789);

        // Frame limit (3) must remain enforced: 1 recorded + 1 step = 2 frames, +2 more would be 4 > 3.
        assert!(matches!(
            ctrl.apply(GuiActionRequest::Play { steps: 2 }),
            Err(StandUiError::FrameLimitExceeded { max_frames: 3, .. })
        ));

        // Branch limit (2) must remain enforced: main + b1 = 2, creating b2 fails.
        ctrl.apply(GuiActionRequest::Branch {
            name: "b1".to_owned(),
        })
        .unwrap();
        assert!(matches!(
            ctrl.apply(GuiActionRequest::Branch {
                name: "b2".to_owned(),
            }),
            Err(StandUiError::BranchLimitExceeded { max_branches: 2 })
        ));
    }

    #[test]
    fn gui_server_handles_charset_json_null_origin_missing_cl_and_options() {
        let ctrl = InteractiveGuiController::new(StandFixturePreset::ModeABaseline);
        let server = InteractiveGuiServer::bind("127.0.0.1:0".parse().unwrap(), ctrl).unwrap();
        let guard = TestServerGuard::spawn(server);
        let addr = guard.addr();
        let port = addr.port();

        // 1. POST /api/action with Content-Type: application/json; charset=utf-8 succeeds.
        let payload = r#"{"action":"step"}"#;
        let (h_ct, b_ct) = http_request(
            addr,
            &format!(
                "POST /api/action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\n\r\n{payload}",
                payload.len()
            ),
        );
        assert!(h_ct.starts_with("HTTP/1.1 200 OK"), "got: {h_ct}");
        let st: InteractiveGuiState = serde_json::from_str(&b_ct).unwrap();
        assert_eq!(st.model.inspector.current_step, 1);

        // 2. POST /api/action with Origin: null rejected with 403 Forbidden.
        let (h_null, _) = http_request(
            addr,
            &format!(
                "POST /api/action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: null\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
                payload.len()
            ),
        );
        assert!(
            h_null.starts_with("HTTP/1.1 403 Forbidden"),
            "expected 403 for Origin: null, got: {h_null}"
        );

        // 3. POST /api/action without Content-Length returns 400 Bad Request (empty JSON body).
        let (h_no_cl, _) = http_request(
            addr,
            &format!(
                "POST /api/action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n\r\n"
            ),
        );
        assert!(
            h_no_cl.starts_with("HTTP/1.1 400 Bad Request"),
            "expected 400 for missing Content-Length, got: {h_no_cl}"
        );

        // 4. OPTIONS /api/action returns 404 Not Found without Access-Control-Allow-Origin.
        let (h_opt, _) = http_request(
            addr,
            &format!("OPTIONS /api/action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert!(
            h_opt.starts_with("HTTP/1.1 404 Not Found"),
            "expected 404 for OPTIONS /api/action, got: {h_opt}"
        );
        assert!(
            !h_opt
                .to_ascii_lowercase()
                .contains("access-control-allow-origin"),
            "OPTIONS response must not emit Access-Control-Allow-Origin: {h_opt}"
        );
    }

    #[test]
    fn gui_server_supports_ipv6_loopback_e2e() {
        let ctrl = InteractiveGuiController::new(StandFixturePreset::ModeABaseline);
        let server = match InteractiveGuiServer::bind("[::1]:0".parse().unwrap(), ctrl) {
            Ok(server) => server,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::AddrNotAvailable | io::ErrorKind::Unsupported
                ) =>
            {
                return;
            }
            Err(err) => panic!("unexpected IPv6 loopback bind error: {err}"),
        };
        let guard = TestServerGuard::spawn(server);
        let addr = guard.addr();
        let port = addr.port();

        let (h_get, b_get) = http_request(
            addr,
            &format!("GET /api/state HTTP/1.1\r\nHost: [::1]:{port}\r\n\r\n"),
        );
        assert!(h_get.starts_with("HTTP/1.1 200 OK"), "got: {h_get}");
        let st_get: InteractiveGuiState = serde_json::from_str(&b_get).unwrap();
        assert_eq!(st_get.model.inspector.current_step, 0);

        let payload = r#"{"action":"step"}"#;
        let (h_post, b_post) = http_request(
            addr,
            &format!(
                "POST /api/action HTTP/1.1\r\nHost: [::1]:{port}\r\nOrigin: http://[::1]:{port}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\n\r\n{payload}",
                payload.len()
            ),
        );
        assert!(h_post.starts_with("HTTP/1.1 200 OK"), "got: {h_post}");
        let st_post: InteractiveGuiState = serde_json::from_str(&b_post).unwrap();
        assert_eq!(st_post.model.inspector.current_step, 1);
    }

    #[test]
    fn gui_state_preserves_u64_max_seed_as_exact_string_and_guards_fetch_race() {
        let session = StandSession::new(u64::MAX, "u64-max-seed");
        let ctrl = InteractiveGuiController::from_session(session);
        let snap = ctrl.snapshot();
        assert_eq!(snap.seed, u64::MAX);
        assert_eq!(snap.seed_str, u64::MAX.to_string());
        assert!(snap.custom_session);

        let server = InteractiveGuiServer::bind("127.0.0.1:0".parse().unwrap(), ctrl).unwrap();
        let guard = TestServerGuard::spawn(server);
        let addr = guard.addr();
        let port = addr.port();

        let (head, body) = http_request(
            addr,
            &format!("GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert!(head.starts_with("HTTP/1.1 200 OK"), "got: {head}");
        let expected_seed_str = u64::MAX.to_string();
        assert!(
            body.contains(&format!(r#""seed_str":"{expected_seed_str}""#)),
            "expected exact seed_str in JSON body: {body}"
        );
        let decoded: InteractiveGuiState = serde_json::from_str(&body).unwrap();
        assert_eq!(decoded.seed, u64::MAX);
        assert_eq!(decoded.seed_str, expected_seed_str);

        assert!(INTERACTIVE_GUI_HTML.contains("state.seed_str ?? state.seed"));
        assert!(INTERACTIVE_GUI_HTML.contains("let reqSeq = 0;"));
        assert!(INTERACTIVE_GUI_HTML.contains("const seq = ++reqSeq;"));
        assert!(INTERACTIVE_GUI_HTML.contains("if (seq !== reqSeq) return;"));
    }

    #[test]
    fn action_400_error_returns_playing_false_and_ui_syncs_playing_card() {
        let ctrl = InteractiveGuiController::new(StandFixturePreset::ModeABaseline);
        let server = InteractiveGuiServer::bind("127.0.0.1:0".parse().unwrap(), ctrl).unwrap();
        let guard = TestServerGuard::spawn(server);
        let addr = guard.addr();
        let port = addr.port();

        // Run a synchronous play burst; after completion server reports Completed with playing = false.
        let play_payload = r#"{"action":"play","steps":1}"#;
        let (h_play, b_play) = http_request(
            addr,
            &format!(
                "POST /api/action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{play_payload}",
                play_payload.len()
            ),
        );
        assert!(h_play.starts_with("HTTP/1.1 200 OK"), "got: {h_play}");
        let st_play: InteractiveGuiState = serde_json::from_str(&b_play).unwrap();
        assert!(!st_play.playing);
        assert_eq!(st_play.operation_status.phase, PlaybackPhase::Completed);

        // Trigger a 400 action error; response must carry both "error" and "playing": false.
        let bad_payload = r#"{"action":"switch","name":"nonexistent"}"#;
        let (h_err, b_err) = http_request(
            addr,
            &format!(
                "POST /api/action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{bad_payload}",
                bad_payload.len()
            ),
        );
        assert!(
            h_err.starts_with("HTTP/1.1 400 Bad Request"),
            "expected 400 Bad Request, got: {h_err}"
        );
        let err_json: serde_json::Value = serde_json::from_str(&b_err).unwrap();
        assert!(
            err_json["error"].is_string(),
            "expected error string: {b_err}"
        );
        assert_eq!(
            err_json["playing"],
            serde_json::json!(false),
            "400 action error must include playing=false: {b_err}"
        );

        // Confirm /api/state also reflects playing = false.
        let (h_state, b_state) = http_request(
            addr,
            &format!("GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert!(h_state.starts_with("HTTP/1.1 200 OK"), "got: {h_state}");
        let st_after: InteractiveGuiState = serde_json::from_str(&b_state).unwrap();
        assert!(!st_after.playing);

        // Confirm browser UI updates the Playing card on !res.ok without clearing #err.
        assert!(INTERACTIVE_GUI_HTML.contains("function updatePlayingCard(playing)"));
        assert!(INTERACTIVE_GUI_HTML.contains("if (data && typeof data.playing === 'boolean')"));
        assert!(INTERACTIVE_GUI_HTML.contains("updatePlayingCard(data.playing);"));
        assert!(INTERACTIVE_GUI_HTML.contains("'playingValue'"));
    }

    #[test]
    fn origin_must_exactly_match_validated_host_rejecting_loopback_alias_mismatch() {
        let bound: SocketAddr = "127.0.0.1:8787".parse().unwrap();
        assert!(is_allowed_origin(
            "http://127.0.0.1:8787",
            "127.0.0.1:8787",
            bound
        ));
        assert!(is_allowed_origin(
            "HTTP://LOCALHOST:8787",
            "localhost:8787",
            bound
        ));
        assert!(is_allowed_origin("http://[::1]:8787", "[::1]:8787", bound));
        assert!(!is_allowed_origin(
            "http://[::1]:8787",
            "127.0.0.1:8787",
            bound
        ));
        assert!(!is_allowed_origin(
            "http://localhost:8787",
            "127.0.0.1:8787",
            bound
        ));
        assert!(!is_allowed_origin(
            "http://127.0.0.1:8787",
            "localhost:8787",
            bound
        ));
        assert!(!is_allowed_origin(
            "http://127.0.0.1:8787",
            "[::1]:8787",
            bound
        ));

        let ctrl = InteractiveGuiController::new(StandFixturePreset::ModeABaseline);
        let server = InteractiveGuiServer::bind("127.0.0.1:0".parse().unwrap(), ctrl).unwrap();
        let guard = TestServerGuard::spawn(server);
        let addr = guard.addr();
        let port = addr.port();

        // Matching Host + Origin succeeds.
        let (h_ok, _) = http_request(
            addr,
            &format!(
                "GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\n\r\n"
            ),
        );
        assert!(h_ok.starts_with("HTTP/1.1 200 OK"), "got: {h_ok}");

        // Mismatched loopback aliases (127.0.0.1 vs [::1] and localhost) must be rejected with 403.
        for mismatched_origin in [
            format!("http://[::1]:{port}"),
            format!("http://localhost:{port}"),
        ] {
            let (h_rej, _) = http_request(
                addr,
                &format!(
                    "GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: {mismatched_origin}\r\n\r\n"
                ),
            );
            assert!(
                h_rej.starts_with("HTTP/1.1 403 Forbidden"),
                "expected 403 for Host 127.0.0.1:{port} + Origin {mismatched_origin}, got: {h_rej}"
            );
        }
    }

    #[test]
    fn is_allowed_origin_normalizes_default_port_80_equivalences() {
        let port80: SocketAddr = "127.0.0.1:80".parse().unwrap();
        assert!(is_allowed_origin(
            "http://127.0.0.1",
            "127.0.0.1:80",
            port80
        ));
        assert!(is_allowed_origin(
            "http://127.0.0.1:80",
            "127.0.0.1",
            port80
        ));
        assert!(is_allowed_origin(
            "http://localhost",
            "localhost:80",
            port80
        ));
        assert!(is_allowed_origin(
            "http://localhost:80",
            "localhost",
            port80
        ));
        assert!(is_allowed_origin("http://[::1]", "[::1]:80", port80));
        assert!(is_allowed_origin("http://[::1]:80", "[::1]", port80));

        // Non-matching hosts, non-80 ports, and non-http schemes remain rejected.
        assert!(!is_allowed_origin(
            "http://localhost",
            "127.0.0.1:80",
            port80
        ));
        assert!(!is_allowed_origin(
            "http://127.0.0.1:8080",
            "127.0.0.1:80",
            port80
        ));
        assert!(!is_allowed_origin(
            "http://127.0.0.1:8080",
            "127.0.0.1",
            port80
        ));
        assert!(!is_allowed_origin(
            "https://127.0.0.1",
            "127.0.0.1:80",
            port80
        ));
        assert!(!is_allowed_origin(
            "http://127.0.0.1:80:80",
            "127.0.0.1:80",
            port80
        ));

        // On non-80 bound ports, :80 is never stripped.
        let non80: SocketAddr = "127.0.0.1:8787".parse().unwrap();
        assert!(!is_allowed_origin(
            "http://127.0.0.1",
            "127.0.0.1:8787",
            non80
        ));
        assert!(!is_allowed_origin(
            "http://127.0.0.1:80",
            "127.0.0.1:8787",
            non80
        ));
    }

    #[test]
    fn interactive_gui_html_serializes_actions_disables_buttons_and_refreshes_on_failure() {
        assert!(INTERACTIVE_GUI_HTML.contains("let actionQueue = Promise.resolve();"));
        assert!(INTERACTIVE_GUI_HTML.contains("function setActionButtonsDisabled(disabled)"));
        assert!(INTERACTIVE_GUI_HTML.contains("setActionButtonsDisabled(true);"));
        assert!(INTERACTIVE_GUI_HTML.contains("setActionButtonsDisabled(false);"));
        assert!(INTERACTIVE_GUI_HTML.contains("actionQueue = actionQueue.then(run, run);"));
        assert!(INTERACTIVE_GUI_HTML.contains("async function refresh(preserveErr)"));
        assert!(INTERACTIVE_GUI_HTML.contains("if (!preserveErr) errEl.textContent = '';"));
        assert!(INTERACTIVE_GUI_HTML.contains("await refresh(true);"));
        assert!(INTERACTIVE_GUI_HTML.contains("if (!name) return;"));
        assert!(INTERACTIVE_GUI_HTML.contains("refresh().finally(() => {"));
        assert!(INTERACTIVE_GUI_HTML
            .contains("if (btn.id === 'btnPause' || btn.id === 'btnStop') return;"));
        assert!(INTERACTIVE_GUI_HTML.contains("document.getElementById('btnPause').addEventListener('click', () => runAction({action:'pause'}));"));
        assert!(INTERACTIVE_GUI_HTML.contains("document.getElementById('btnStop').addEventListener('click', () => runAction({action:'stop'}));"));
    }

    #[test]
    fn csp_uses_exact_inline_script_and_style_sha256_hashes_without_unsafe_inline() {
        // Verify pure-Rust SHA-256 + Base64 against NIST FIPS 180-4 / RFC 4648 known answers.
        assert_eq!(
            base64_encode(&sha256(b"")),
            "47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="
        );
        assert_eq!(
            base64_encode(&sha256(b"abc")),
            "ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0="
        );
        assert_eq!(
            base64_encode(&sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "JI1qYdIGOLjlwCaTDD5gOaM85Flk/yFn9uzt1BnbBsE="
        );

        // Ensure INTERACTIVE_GUI_HTML has exactly one inline <script> and one inline <style> block,
        // and no inline style="..." attributes.
        assert_eq!(INTERACTIVE_GUI_HTML.matches("<script>").count(), 1);
        assert_eq!(INTERACTIVE_GUI_HTML.matches("</script>").count(), 1);
        assert_eq!(INTERACTIVE_GUI_HTML.matches("<style>").count(), 1);
        assert_eq!(INTERACTIVE_GUI_HTML.matches("</style>").count(), 1);
        assert!(!INTERACTIVE_GUI_HTML.contains("style="));

        let script = extract_inline_script_body(INTERACTIVE_GUI_HTML);
        let computed_script = format!("'sha256-{}'", base64_encode(&sha256(script.as_bytes())));
        assert_eq!(inline_script_csp_hash(), computed_script);
        assert_eq!(
            inline_script_csp_hash(),
            "'sha256-egOvhnV8utaVoM916oHat1eC/vQ5dOwLreq9AOsIED8='"
        );

        let style = extract_inline_style_body(INTERACTIVE_GUI_HTML);
        let computed_style = format!("'sha256-{}'", base64_encode(&sha256(style.as_bytes())));
        assert_eq!(inline_style_csp_hash(), computed_style);
        assert_eq!(
            inline_style_csp_hash(),
            "'sha256-R+Mxo4qBKq0X0Q9l7NiNck9gDuEc9Q4WX7Lj5+DryKk='"
        );

        let csp = content_security_policy_header();
        assert!(csp.contains(&format!("script-src {computed_script};")));
        assert!(csp.contains(&format!("style-src {computed_style};")));
        assert!(csp.contains("form-action 'none';"));
        assert!(!csp.contains("form-action 'self'"));
        assert!(!csp.contains("'unsafe-inline'"));
    }

    #[test]
    fn play_rejects_steps_exceeding_max_play_burst_steps_fail_closed() {
        // 1. Controller rejects MAX_PLAY_BURST_STEPS + 1 with InvalidActionParameter and resets playing.
        let mut ctrl = InteractiveGuiController::new(StandFixturePreset::ModeABaseline);
        let st_one = ctrl.apply(GuiActionRequest::Play { steps: 1 }).unwrap();
        assert!(!st_one.playing);
        assert_eq!(st_one.operation_status.phase, PlaybackPhase::Completed);
        let err = ctrl
            .apply(GuiActionRequest::Play {
                steps: MAX_PLAY_BURST_STEPS + 1,
            })
            .unwrap_err();
        assert!(
            matches!(err, StandUiError::InvalidActionParameter(_)),
            "expected InvalidActionParameter, got: {err:?}"
        );
        let snap = ctrl.snapshot();
        assert!(!snap.playing);
        assert_eq!(snap.model.inspector.current_step, 1);

        // 2. HTTP POST /api/action returns 400 Bad Request with playing=false.
        let server = InteractiveGuiServer::bind("127.0.0.1:0".parse().unwrap(), ctrl).unwrap();
        let guard = TestServerGuard::spawn(server);
        let addr = guard.addr();
        let port = addr.port();
        let payload = format!(
            r#"{{"action":"play","steps":{}}}"#,
            MAX_PLAY_BURST_STEPS + 1
        );
        let (head, body) = http_request(
            addr,
            &format!(
                "POST /api/action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
                payload.len()
            ),
        );
        assert!(
            head.starts_with("HTTP/1.1 400 Bad Request"),
            "expected 400 Bad Request, got: {head}"
        );
        let err_json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(err_json["playing"], serde_json::json!(false));
        assert!(
            err_json["error"]
                .as_str()
                .is_some_and(|msg| msg.contains("exceeds maximum burst")),
            "expected burst limit error message, got: {body}"
        );
    }

    fn http_request_with_eof(addr: SocketAddr, req: &[u8]) -> (String, String) {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(SOCKET_IO_TIMEOUT)).unwrap();
        let _ = s.write_all(req);
        let _ = s.flush();
        let _ = s.shutdown(std::net::Shutdown::Write);
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        let (head, body) = resp.split_once("\r\n\r\n").unwrap();
        (head.to_string(), body.to_string())
    }

    #[test]
    fn http_parser_errors_and_serve_one_actions_table_driven() {
        // (a) & (b) Table-driven 431 and 400 parser error coverage.
        let ctrl = InteractiveGuiController::new(StandFixturePreset::ModeABaseline);
        let server = InteractiveGuiServer::bind("127.0.0.1:0".parse().unwrap(), ctrl).unwrap();
        let guard = TestServerGuard::spawn(server);
        let addr = guard.addr();
        let port = addr.port();

        let oversized_path = "a".repeat(MAX_HTTP_HEAD_BYTES + 16);
        let chunk_val = "v".repeat(2100);
        let oversized_header_sum = format!(
            "GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Pad-1: {chunk_val}\r\nX-Pad-2: {chunk_val}\r\nX-Pad-3: {chunk_val}\r\nX-Pad-4: {chunk_val}\r\n\r\n"
        );
        let mut non_utf8_header =
            format!("GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Bad: ").into_bytes();
        non_utf8_header.push(0xFF);
        non_utf8_header.extend_from_slice(b"\r\n\r\n");
        let cases: [(&str, Vec<u8>, &str, &str); 9] = [
            (
                "431_oversized_request_line",
                format!("GET /{oversized_path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n")
                    .into_bytes(),
                "HTTP/1.1 431 Request Header Fields Too Large",
                "request line too large",
            ),
            (
                "431_oversized_header_sum",
                oversized_header_sum.into_bytes(),
                "HTTP/1.1 431 Request Header Fields Too Large",
                "request headers exceed limit",
            ),
            (
                "400_unsupported_http_version",
                format!("GET /api/state HTTP/2.0\r\nHost: 127.0.0.1:{port}\r\n\r\n")
                    .into_bytes(),
                "HTTP/1.1 400 Bad Request",
                "unsupported HTTP version",
            ),
            (
                "400_header_without_colon",
                format!(
                    "GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nMalformedHeaderWithoutColon\r\n\r\n"
                )
                .into_bytes(),
                "HTTP/1.1 400 Bad Request",
                "malformed header syntax",
            ),
            (
                "400_invalid_header_name_token",
                format!(
                    "GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nBad Header: value\r\n\r\n"
                )
                .into_bytes(),
                "HTTP/1.1 400 Bad Request",
                "invalid header name",
            ),
            (
                "400_premature_eof_in_headers",
                format!("GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n").into_bytes(),
                "HTTP/1.1 400 Bad Request",
                "premature EOF in HTTP headers",
            ),
            (
                "400_truncated_post_body",
                format!(
                    "POST /api/action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: 64\r\n\r\n{{\"action\":\"step\"}}"
                )
                .into_bytes(),
                "HTTP/1.1 400 Bad Request",
                "incomplete request body",
            ),
            (
                "400_non_utf8_header_bytes",
                non_utf8_header,
                "HTTP/1.1 400 Bad Request",
                "malformed HTTP header",
            ),
            (
                "400_del_control_char_in_header_value",
                format!(
                    "GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Del: bad\x7Fval\r\n\r\n"
                )
                .into_bytes(),
                "HTTP/1.1 400 Bad Request",
                "invalid control character in header value",
            ),
        ];

        for (name, raw_req, expected_status, expected_err) in cases {
            let (head, body) = http_request_with_eof(addr, &raw_req);
            assert!(
                head.starts_with(expected_status),
                "case {name}: expected `{expected_status}`, got head: {head}"
            );
            assert!(
                head.contains("Cross-Origin-Resource-Policy: same-origin"),
                "case {name}: missing Cross-Origin-Resource-Policy header: {head}"
            );
            assert!(
                head.contains("Referrer-Policy: no-referrer"),
                "case {name}: missing Referrer-Policy header: {head}"
            );
            assert!(
                body.contains(expected_err),
                "case {name}: expected error `{expected_err}`, got body: {body}"
            );
        }
        drop(guard);

        // (c) InteractiveGuiServer::serve_one and HTTP actions:
        // play -> pause -> back -> replay -> fault_clear -> profile_reset.
        let mut session = StandSession::new(42, "serve-one-actions-test");
        session
            .inject_fault(
                Some("custom:unfired_probe".to_owned()),
                ucc_sim_runtime::FaultPoint::BeforeStart,
                ucc_sim_runtime::FaultKind::Timeout,
                None,
            )
            .unwrap();
        session
            .apply_adversarial_profile(ucc_sim_runtime::AdversarialProfile::WorstCaseAmbient {
                ambient_temp_c: 42.0,
            })
            .unwrap();
        assert_eq!(session.inspector_view().pending_faults, 1);
        assert_eq!(
            session.inspector_view().active_profiles,
            vec!["worst_case_ambient".to_owned()]
        );

        let ctrl_one = InteractiveGuiController::from_session(session);
        let mut server_one =
            InteractiveGuiServer::bind("127.0.0.1:0".parse().unwrap(), ctrl_one).unwrap();
        let addr_one = server_one.local_addr().unwrap();
        let port_one = addr_one.port();

        let action_cases: [(&str, &str, bool, usize, usize, usize); 6] = [
            ("play", r#"{"action":"play","steps":2}"#, false, 2, 1, 1),
            ("pause", r#"{"action":"pause"}"#, false, 2, 1, 1),
            ("back", r#"{"action":"back"}"#, false, 1, 1, 1),
            ("replay", r#"{"action":"replay"}"#, false, 0, 1, 1),
            ("fault_clear", r#"{"action":"fault_clear"}"#, false, 0, 0, 1),
            (
                "profile_reset",
                r#"{"action":"profile_reset"}"#,
                false,
                0,
                0,
                0,
            ),
        ];
        let total_requests = action_cases.len();
        let serve_handle = thread::spawn(move || {
            for _ in 0..total_requests {
                server_one.serve_one().unwrap();
            }
        });

        for (
            name,
            payload,
            expected_playing,
            expected_step,
            expected_pending_faults,
            expected_active_profiles,
        ) in action_cases
        {
            let (head, body) = http_request(
                addr_one,
                &format!(
                    "POST /api/action HTTP/1.1\r\nHost: 127.0.0.1:{port_one}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
                    payload.len()
                ),
            );
            assert!(
                head.starts_with("HTTP/1.1 200 OK"),
                "action {name}: expected 200 OK, got: {head}"
            );
            let st: InteractiveGuiState = serde_json::from_str(&body).unwrap();
            assert_eq!(st.playing, expected_playing, "action {name}: playing");
            assert_eq!(
                st.model.inspector.current_step, expected_step,
                "action {name}: current_step"
            );
            assert_eq!(
                st.model.inspector.pending_faults, expected_pending_faults,
                "action {name}: pending_faults"
            );
            assert_eq!(
                st.model.inspector.active_profiles.len(),
                expected_active_profiles,
                "action {name}: active_profiles"
            );
        }

        serve_handle.join().unwrap();
    }

    #[test]
    fn gui_server_rejects_expect_100_continue_with_417_expectation_failed() {
        let ctrl = InteractiveGuiController::new(StandFixturePreset::ModeABaseline);
        let server = InteractiveGuiServer::bind("127.0.0.1:0".parse().unwrap(), ctrl).unwrap();
        let guard = TestServerGuard::spawn(server);
        let addr = guard.addr();
        let port = addr.port();

        // Simulate a curl-style POST with Expect: 100-continue that sends only the headers
        // and waits for the server's response before transmitting the body.
        let started = Instant::now();
        let (head, body) = http_request(
            addr,
            &format!(
                "POST /api/action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: 17\r\nExpect: 100-continue\r\n\r\n"
            ),
        );
        let elapsed = started.elapsed();
        assert!(
            head.starts_with("HTTP/1.1 417 Expectation Failed"),
            "expected 417 Expectation Failed for Expect: 100-continue, got: {head}"
        );
        assert!(
            body.contains("Expect header is not supported"),
            "unexpected 417 body: {body}"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "Expect: 100-continue stalled instead of returning 417 immediately: elapsed={elapsed:?}"
        );
    }

    #[test]
    fn gui_server_connection_limiter_saturation_and_backpressure() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ctrl = InteractiveGuiController::new(StandFixturePreset::ModeABaseline);
        let guard = TestServerGuard::spawn_with_timeout(listener, ctrl, SOCKET_IO_TIMEOUT);
        let addr = guard.addr();
        let port = addr.port();

        // Saturate all MAX_CONCURRENT_CONNECTIONS worker slots with stalled TCP clients.
        let mut stalled: Vec<TcpStream> = (0..MAX_CONCURRENT_CONNECTIONS)
            .map(|_| TcpStream::connect(addr).unwrap())
            .collect();
        assert!(
            guard
                .limiter()
                .wait_until_active_at_least(MAX_CONCURRENT_CONNECTIONS, Duration::from_secs(2)),
            "server did not saturate all {MAX_CONCURRENT_CONNECTIONS} connection slots in time"
        );

        // Issue a (MAX_CONCURRENT_CONNECTIONS + 1)-th request that must queue behind the limiter.
        let (tx, rx) = std::sync::mpsc::channel();
        let queued = thread::spawn(move || {
            let resp = http_request(
                addr,
                &format!("GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
            );
            let _ = tx.send(resp);
        });

        // While all MAX_CONCURRENT_CONNECTIONS slots remain held, the queued request must stay blocked.
        assert!(
            matches!(
                rx.recv_timeout(Duration::from_millis(80)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ),
            "queued request completed while all connection slots were still saturated"
        );

        // Release one stalled client so a ConnectionSlot frees up for the queued request.
        drop(stalled.pop());

        let (head, body) = rx
            .recv_timeout(Duration::from_secs(1))
            .expect("queued request did not complete after releasing a stalled slot");
        queued.join().unwrap();
        assert!(
            head.starts_with("HTTP/1.1 200 OK"),
            "expected queued GET /api/state to return 200 OK, got: {head}"
        );
        let state: InteractiveGuiState = serde_json::from_str(&body).unwrap();
        assert_eq!(state.fixture, StandFixturePreset::ModeABaseline);

        drop(stalled);
        drop(guard);
    }

    #[test]
    fn connection_limiter_idle_accept_loop_does_not_inflate_active_count() {
        // 1. Pre-accept slot reservation must not count toward accepted active workers.
        let limiter = ConnectionLimiter::new(4);
        let mut slot = limiter.acquire();
        assert_eq!(limiter.active_count(), 0);
        assert!(
            !limiter.wait_until_active_at_least(1, Duration::from_millis(25)),
            "pre-accept slot reservation must not unblock wait_until_active_at_least"
        );
        slot.mark_accepted();
        assert_eq!(limiter.active_count(), 1);
        assert!(limiter.wait_until_active_at_least(1, Duration::from_millis(25)));
        drop(slot);
        assert_eq!(limiter.active_count(), 0);

        // 2. An idle server accept loop with zero connected clients must report 0 active workers.
        let ctrl = InteractiveGuiController::new(StandFixturePreset::ModeABaseline);
        let server = InteractiveGuiServer::bind("127.0.0.1:0".parse().unwrap(), ctrl).unwrap();
        let guard = TestServerGuard::spawn(server);
        assert!(
            !guard
                .limiter()
                .wait_until_active_at_least(1, Duration::from_millis(80)),
            "idle accept loop inflated active worker count"
        );
        assert_eq!(guard.limiter().active_count(), 0);
    }

    #[test]
    fn gui_server_serve_until_stops_cooperatively() {
        let ctrl = InteractiveGuiController::new(StandFixturePreset::ModeABaseline);
        let mut server = InteractiveGuiServer::bind("127.0.0.1:0".parse().unwrap(), ctrl).unwrap();
        let addr = server.local_addr().unwrap();
        let port = addr.port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let handle = thread::spawn(move || server.serve_until(&stop_bg));

        let (head, body) = http_request(
            addr,
            &format!("GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert!(
            head.starts_with("HTTP/1.1 200 OK"),
            "expected 200 OK before shutdown, got: {head}"
        );
        let state: InteractiveGuiState = serde_json::from_str(&body).unwrap();
        assert_eq!(state.fixture, StandFixturePreset::ModeABaseline);

        // Wait briefly so the server is completely idle in its accept loop, then stop without
        // opening any dummy TCP connection.
        thread::sleep(Duration::from_millis(40));
        let stop_started = Instant::now();
        stop.store(true, Ordering::Release);

        let res = handle.join().expect("serve_until thread panicked");
        let stop_elapsed = stop_started.elapsed();
        assert!(res.is_ok(), "serve_until returned error: {res:?}");
        assert!(
            stop_elapsed < Duration::from_secs(2),
            "serve_until did not stop promptly while idle: elapsed={stop_elapsed:?}"
        );
    }

    #[test]
    fn gui_server_serve_until_stops_idle_with_zero_connections() {
        let ctrl = InteractiveGuiController::new(StandFixturePreset::ModeABaseline);
        let mut server = InteractiveGuiServer::bind("127.0.0.1:0".parse().unwrap(), ctrl).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let handle = thread::spawn(move || server.serve_until(&stop_bg));

        // Let the server enter its idle accept loop without ever opening a TCP connection.
        thread::sleep(Duration::from_millis(40));
        let stop_started = Instant::now();
        stop.store(true, Ordering::Release);

        let res = handle.join().expect("serve_until thread panicked");
        let stop_elapsed = stop_started.elapsed();
        assert!(res.is_ok(), "serve_until returned error: {res:?}");
        assert!(
            stop_elapsed < Duration::from_secs(1),
            "serve_until did not stop promptly with zero connections: elapsed={stop_elapsed:?}"
        );
    }

    #[test]
    fn gui_unified_operation_status_transitions_before_during_after() {
        // 1. Before (Idle) -> During (Playing via step hook) -> After (Completed, playing=false)
        let observed = Arc::new(Mutex::new(Vec::<OperationStatus>::new()));
        let observed_hook = Arc::clone(&observed);
        let clock = PlaybackClock::new().with_step_hook(move |_step, status, _ctrl| {
            observed_hook.lock().unwrap().push(status.clone());
        });
        let ctrl = InteractiveGuiController::new(StandFixturePreset::ModeABaseline)
            .with_playback_clock(clock);

        assert_eq!(ctrl.operation_status(), OperationStatus::idle());

        let server = InteractiveGuiServer::bind("127.0.0.1:0".parse().unwrap(), ctrl).unwrap();
        let guard = TestServerGuard::spawn(server);
        let addr = guard.addr();
        let port = addr.port();

        // Before: GET /api/state reports Idle, playing=false
        let (h0, b0) = http_request(
            addr,
            &format!("GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert!(h0.starts_with("HTTP/1.1 200 OK"));
        let st0: InteractiveGuiState = serde_json::from_str(&b0).unwrap();
        assert_eq!(st0.operation_status, OperationStatus::idle());
        assert!(!st0.playing);

        // Execute Play (+4) over HTTP
        let payload = r#"{"action":"play","steps":4}"#;
        let (h1, b1) = http_request(
            addr,
            &format!(
                "POST /api/action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
                payload.len()
            ),
        );
        assert!(h1.starts_with("HTTP/1.1 200 OK"));
        let st1: InteractiveGuiState = serde_json::from_str(&b1).unwrap();
        assert_eq!(st1.operation_status, OperationStatus::completed(4));
        assert!(!st1.playing);
        assert_eq!(st1.model.inspector.current_step, 4);

        // During: step hook observed Playing at steps 0..=4
        {
            let during = observed.lock().unwrap();
            assert_eq!(during.len(), 5);
            for (idx, st) in during.iter().enumerate() {
                assert_eq!(st.phase, PlaybackPhase::Playing);
                assert!(st.playing);
                assert_eq!(st.last_completed_steps, idx as u64);
            }
        }

        // After: GET /api/state matches Completed, playing=false
        let (h2, b2) = http_request(
            addr,
            &format!("GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert!(h2.starts_with("HTTP/1.1 200 OK"));
        let st2: InteractiveGuiState = serde_json::from_str(&b2).unwrap();
        assert_eq!(st2.operation_status, OperationStatus::completed(4));
        assert!(!st2.playing);
        drop(guard);

        // 2. Cooperative pause during playback -> Paused (playing=false, last_completed_steps=2)
        let clock_pause = PlaybackClock::new().with_step_hook(|step, status, ctrl| {
            assert_eq!(status.phase, PlaybackPhase::Playing);
            assert!(status.playing);
            if step == 2 {
                ctrl.pause();
            }
        });
        let mut ctrl_pause = InteractiveGuiController::new(StandFixturePreset::ModeABaseline)
            .with_playback_clock(clock_pause);
        let st_paused = ctrl_pause
            .apply(GuiActionRequest::Play { steps: 5 })
            .unwrap();
        assert_eq!(st_paused.operation_status, OperationStatus::paused(2));
        assert!(!st_paused.playing);
        assert_eq!(st_paused.model.inspector.current_step, 2);

        // 3. Cooperative stop during playback -> Stopped (playing=false, last_completed_steps=1)
        let clock_stop = PlaybackClock::new().with_step_hook(|step, status, ctrl| {
            assert_eq!(status.phase, PlaybackPhase::Playing);
            assert!(status.playing);
            if step == 1 {
                ctrl.stop();
            }
        });
        let mut ctrl_stop = InteractiveGuiController::new(StandFixturePreset::ModeABaseline)
            .with_playback_clock(clock_stop);
        let st_stopped = ctrl_stop
            .apply(GuiActionRequest::Play { steps: 5 })
            .unwrap();
        assert_eq!(st_stopped.operation_status, OperationStatus::stopped(1));
        assert!(!st_stopped.playing);
        assert_eq!(st_stopped.model.inspector.current_step, 1);

        // 4. Explicit Stop action transitions status to Stopped
        let st_explicit_stop = ctrl_pause.apply(GuiActionRequest::Stop).unwrap();
        assert_eq!(
            st_explicit_stop.operation_status.phase,
            PlaybackPhase::Stopped
        );
        assert!(!st_explicit_stop.playing);
    }

    #[test]
    fn mode_a_golden_replay_repetition_is_bit_exact_across_pause_resume_and_reset() {
        for preset in [
            StandFixturePreset::ModeABaseline,
            StandFixturePreset::ModeAThermalStress,
        ] {
            let total_steps = 12usize;

            // Golden run 1: straight deterministic execution for 12 steps.
            let mut ctrl_golden = InteractiveGuiController::new(preset);
            let golden_state = ctrl_golden
                .apply(GuiActionRequest::Play { steps: total_steps })
                .unwrap();
            assert_eq!(
                golden_state.operation_status,
                OperationStatus::completed(total_steps as u64)
            );
            assert_eq!(golden_state.model.inspector.current_step, total_steps);
            let golden_json = serde_json::to_string(&golden_state.model).unwrap();

            // Run 2: cooperative pause after 4 steps -> resume/play 8 steps -> replay (reset to 0) -> play 12 steps.
            let paused_once = Arc::new(AtomicBool::new(false));
            let paused_once_hook = Arc::clone(&paused_once);
            let clock = PlaybackClock::new().with_step_hook(move |step, _status, ctrl| {
                if step == 4 && !paused_once_hook.swap(true, Ordering::AcqRel) {
                    ctrl.pause();
                }
            });
            let mut ctrl_repeat = InteractiveGuiController::new(preset).with_playback_clock(clock);

            let st_paused = ctrl_repeat
                .apply(GuiActionRequest::Play { steps: total_steps })
                .unwrap();
            assert_eq!(st_paused.operation_status, OperationStatus::paused(4));
            assert_eq!(st_paused.model.inspector.current_step, 4);

            // Resume remaining 8 steps to reach step 12.
            ctrl_repeat.playback_control().resume();
            let st_resumed = ctrl_repeat
                .apply(GuiActionRequest::Play {
                    steps: total_steps - 4,
                })
                .unwrap();
            assert_eq!(st_resumed.operation_status, OperationStatus::completed(8));
            assert_eq!(st_resumed.model.inspector.current_step, total_steps);
            assert_eq!(
                st_resumed.model.inspector.snapshot_sha256,
                golden_state.model.inspector.snapshot_sha256
            );
            assert_eq!(
                serde_json::to_string(&st_resumed.model).unwrap(),
                golden_json
            );

            // Reset to step 0 via Replay, then play all 12 steps again.
            let st_reset = ctrl_repeat.apply(GuiActionRequest::Replay).unwrap();
            assert_eq!(st_reset.operation_status, OperationStatus::idle());
            assert_eq!(st_reset.model.inspector.current_step, 0);

            let st_replayed = ctrl_repeat
                .apply(GuiActionRequest::Play { steps: total_steps })
                .unwrap();
            assert_eq!(
                st_replayed.operation_status,
                OperationStatus::completed(total_steps as u64)
            );
            assert_eq!(
                st_replayed.model.inspector.snapshot_sha256,
                golden_state.model.inspector.snapshot_sha256
            );
            assert_eq!(
                serde_json::to_string(&st_replayed.model).unwrap(),
                golden_json
            );

            // Verify every single frame 0..=12 has bit-exact telemetry and snapshot SHA256.
            for step in 0..=total_steps {
                let g = ctrl_golden
                    .apply(GuiActionRequest::Seek { step })
                    .unwrap()
                    .model
                    .inspector;
                let r = ctrl_repeat
                    .apply(GuiActionRequest::Seek { step })
                    .unwrap()
                    .model
                    .inspector;
                assert_eq!(g.snapshot_sha256, r.snapshot_sha256, "step {step} sha256");
                assert_eq!(g.awake_ns, r.awake_ns, "step {step} awake_ns");
                assert_eq!(g.boot_ns, r.boot_ns, "step {step} boot_ns");
                assert_eq!(
                    g.cpu_temp_c.to_bits(),
                    r.cpu_temp_c.to_bits(),
                    "step {step} cpu_temp_c"
                );
                assert_eq!(
                    g.gpu_temp_c.to_bits(),
                    r.gpu_temp_c.to_bits(),
                    "step {step} gpu_temp_c"
                );
                assert_eq!(
                    g.heatsink_temp_c.to_bits(),
                    r.heatsink_temp_c.to_bits(),
                    "step {step} heatsink_temp_c"
                );
                assert_eq!(
                    g.fan_duty_pct.to_bits(),
                    r.fan_duty_pct.to_bits(),
                    "step {step} fan_duty_pct"
                );
                assert_eq!(g.verdict, r.verdict, "step {step} verdict");
            }
        }
    }

    #[test]
    fn gui_http_concurrent_pause_and_stop_interrupt_in_flight_play_burst() {
        for (action_name, expected_phase) in [
            ("pause", PlaybackPhase::Paused),
            ("stop", PlaybackPhase::Stopped),
        ] {
            let entered_step2 = Arc::new((Mutex::new(false), Condvar::new()));
            let entered_step2_hook = Arc::clone(&entered_step2);
            let saw_signal = Arc::new(AtomicBool::new(false));
            let saw_signal_hook = Arc::clone(&saw_signal);

            let clock = PlaybackClock::new().with_step_hook(move |step, status, ctrl| {
                assert_eq!(status.phase, PlaybackPhase::Playing);
                assert!(status.playing);
                if step == 2 {
                    {
                        let (lock, cvar) = &*entered_step2_hook;
                        let mut flag = lock.lock().unwrap();
                        *flag = true;
                        cvar.notify_all();
                    }
                    // Wait cooperatively for the concurrent HTTP Pause/Stop request to signal
                    // `PlaybackControl` before it attempts to acquire `controller.lock()`.
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while Instant::now() < deadline {
                        if ctrl.is_paused() || ctrl.is_stopped() {
                            saw_signal_hook.store(true, Ordering::Release);
                            break;
                        }
                        thread::sleep(Duration::from_millis(1));
                    }
                }
            });

            let ctrl = InteractiveGuiController::new(StandFixturePreset::ModeABaseline)
                .with_playback_clock(clock);
            let server = InteractiveGuiServer::bind("127.0.0.1:0".parse().unwrap(), ctrl).unwrap();
            let guard = TestServerGuard::spawn(server);
            let addr = guard.addr();
            let port = addr.port();

            // Launch a long Play burst in a background thread.
            let play_handle = thread::spawn(move || {
                let payload = r#"{"action":"play","steps":20}"#;
                http_request(
                    addr,
                    &format!(
                        "POST /api/action HTTP/1.1
Host: 127.0.0.1:{port}
Content-Type: application/json
Content-Length: {}

{payload}",
                        payload.len()
                    ),
                )
            });

            // Wait until the Play burst is actively holding `controller.lock()` at step 2.
            {
                let (lock, cvar) = &*entered_step2;
                let mut flag = lock.lock().unwrap();
                let deadline = Instant::now() + Duration::from_secs(2);
                while !*flag {
                    let rem = deadline
                        .checked_duration_since(Instant::now())
                        .expect("Play burst did not reach step 2 in time");
                    let (g, wait_res) = cvar.wait_timeout(flag, rem).unwrap();
                    flag = g;
                    assert!(
                        !wait_res.timed_out() || *flag,
                        "Play burst did not reach step 2 in time"
                    );
                }
            }

            // Send concurrent HTTP Pause/Stop while Play is still executing.
            let ctrl_payload = format!(r#"{{"action":"{action_name}"}}"#);
            let (ctrl_head, ctrl_body) = http_request(
                addr,
                &format!(
                    "POST /api/action HTTP/1.1
Host: 127.0.0.1:{port}
Content-Type: application/json
Content-Length: {}

{ctrl_payload}",
                    ctrl_payload.len()
                ),
            );
            assert!(
                ctrl_head.starts_with("HTTP/1.1 200 OK"),
                "{action_name} returned non-200: {ctrl_head}"
            );
            let ctrl_state: InteractiveGuiState = serde_json::from_str(&ctrl_body).unwrap();
            assert_eq!(ctrl_state.operation_status.phase, expected_phase);
            assert!(!ctrl_state.playing);
            assert_eq!(ctrl_state.model.inspector.current_step, 2);

            let (play_head, play_body) = play_handle.join().expect("play thread panicked");
            assert!(
                play_head.starts_with("HTTP/1.1 200 OK"),
                "play returned non-200: {play_head}"
            );
            let play_state: InteractiveGuiState = serde_json::from_str(&play_body).unwrap();
            assert_eq!(play_state.operation_status.phase, expected_phase);
            assert_eq!(play_state.operation_status.last_completed_steps, 2);
            assert!(!play_state.playing);
            assert_eq!(play_state.model.inspector.current_step, 2);
            assert!(
                saw_signal.load(Ordering::Acquire),
                "step hook must observe cooperative {action_name} signal before Play finishes"
            );
        }
    }

    #[test]
    fn stop_pause_step_keeps_playback_signal_synchronized_with_phase() {
        use crate::session::PlaybackSignal;

        let mut ctrl = InteractiveGuiController::new(StandFixturePreset::ModeABaseline);
        let control = ctrl.playback_control();

        let st_stop = ctrl.apply(GuiActionRequest::Stop).unwrap();
        assert_eq!(st_stop.operation_status.phase, PlaybackPhase::Stopped);
        assert_eq!(ctrl.operation_status().phase, PlaybackPhase::Stopped);
        assert_eq!(control.signal(), PlaybackSignal::Stop);

        let st_pause = ctrl.apply(GuiActionRequest::Pause).unwrap();
        assert_eq!(st_pause.operation_status.phase, PlaybackPhase::Paused);
        assert_eq!(ctrl.operation_status().phase, PlaybackPhase::Paused);
        assert_eq!(control.signal(), PlaybackSignal::Pause);

        let st_step = ctrl.apply(GuiActionRequest::Step).unwrap();
        assert_eq!(st_step.operation_status.phase, PlaybackPhase::Completed);
        assert_eq!(ctrl.operation_status().phase, PlaybackPhase::Completed);
        assert_eq!(control.signal(), PlaybackSignal::Continue);

        // Also verify Back and Seek clear a prior Stop signal when entering Paused,
        // while Branch/Switch/FaultClear/ProfileReset preserve Paused/Stopped phase & signal sync.
        ctrl.apply(GuiActionRequest::Stop).unwrap();
        assert_eq!(control.signal(), PlaybackSignal::Stop);
        ctrl.apply(GuiActionRequest::Back).unwrap();
        assert_eq!(ctrl.operation_status().phase, PlaybackPhase::Paused);
        assert_eq!(control.signal(), PlaybackSignal::Pause);

        ctrl.apply(GuiActionRequest::Stop).unwrap();
        assert_eq!(control.signal(), PlaybackSignal::Stop);
        ctrl.apply(GuiActionRequest::Seek { step: 0 }).unwrap();
        assert_eq!(ctrl.operation_status().phase, PlaybackPhase::Paused);
        assert_eq!(control.signal(), PlaybackSignal::Pause);

        for (is_stop, expected_phase, expected_signal, branch_name) in [
            (
                true,
                PlaybackPhase::Stopped,
                PlaybackSignal::Stop,
                "sync-branch-stopped",
            ),
            (
                false,
                PlaybackPhase::Paused,
                PlaybackSignal::Pause,
                "sync-branch-paused",
            ),
        ] {
            let set_phase = |c: &mut InteractiveGuiController| {
                if is_stop {
                    c.apply(GuiActionRequest::Stop).unwrap();
                } else {
                    c.apply(GuiActionRequest::Pause).unwrap();
                }
            };

            set_phase(&mut ctrl);
            let st_branch = ctrl
                .apply(GuiActionRequest::Branch {
                    name: branch_name.to_owned(),
                })
                .unwrap();
            assert_eq!(st_branch.operation_status.phase, expected_phase);
            assert_eq!(control.signal(), expected_signal);

            set_phase(&mut ctrl);
            let st_switch = ctrl
                .apply(GuiActionRequest::Switch {
                    name: "main".to_owned(),
                })
                .unwrap();
            assert_eq!(st_switch.operation_status.phase, expected_phase);
            assert_eq!(control.signal(), expected_signal);

            set_phase(&mut ctrl);
            let st_fault = ctrl.apply(GuiActionRequest::FaultClear).unwrap();
            assert_eq!(st_fault.operation_status.phase, expected_phase);
            assert_eq!(control.signal(), expected_signal);

            set_phase(&mut ctrl);
            let st_prof = ctrl.apply(GuiActionRequest::ProfileReset).unwrap();
            assert_eq!(st_prof.operation_status.phase, expected_phase);
            assert_eq!(control.signal(), expected_signal);
        }

        // Transitioning to Failed from Stopped or Paused clears stale Pause/Stop flags.
        ctrl.apply(GuiActionRequest::Stop).unwrap();
        assert_eq!(control.signal(), PlaybackSignal::Stop);
        assert!(ctrl.apply(GuiActionRequest::Seek { step: 999 }).is_err());
        assert_eq!(ctrl.operation_status().phase, PlaybackPhase::Failed);
        assert_eq!(control.signal(), PlaybackSignal::Continue);
        assert!(!control.is_paused());
        assert!(!control.is_stopped());

        ctrl.apply(GuiActionRequest::Pause).unwrap();
        assert_eq!(control.signal(), PlaybackSignal::Pause);
        assert!(ctrl
            .apply(GuiActionRequest::Switch {
                name: "does-not-exist".to_owned(),
            })
            .is_err());
        assert_eq!(ctrl.operation_status().phase, PlaybackPhase::Failed);
        assert_eq!(control.signal(), PlaybackSignal::Continue);
        assert!(!control.is_paused());
        assert!(!control.is_stopped());

        // Recovering from Failed via FaultClear returns to Idle with cleared signals.
        let st_recover = ctrl.apply(GuiActionRequest::FaultClear).unwrap();
        assert_eq!(st_recover.operation_status.phase, PlaybackPhase::Idle);
        assert_eq!(control.signal(), PlaybackSignal::Continue);
    }

    #[test]
    fn json_api_state_rev_increases_monotonically_and_gui_guards_stale_revs() {
        let controller = InteractiveGuiController::new(StandFixturePreset::ModeABaseline);
        let mut server =
            InteractiveGuiServer::bind("127.0.0.1:0".parse().unwrap(), controller).unwrap();
        let addr = server.local_addr().unwrap();
        let port = addr.port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let server_thread = thread::spawn(move || server.serve_until(&stop_flag).unwrap());

        let get_state = || {
            let (head, body) = http_request(
                addr,
                &format!(
                    "GET /api/state HTTP/1.1
Host: 127.0.0.1:{port}

"
                ),
            );
            assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
            serde_json::from_str::<InteractiveGuiState>(&body).unwrap()
        };
        let post_action = |payload: &str| {
            http_request(
                addr,
                &format!(
                    "POST /api/action HTTP/1.1
Host: 127.0.0.1:{port}
Content-Type: application/json
Content-Length: {}

{payload}",
                    payload.len()
                ),
            )
        };

        let st0 = get_state();
        assert_eq!(st0.state_rev, 0);

        let (h1, b1) = post_action(r#"{"action":"step"}"#);
        assert!(h1.starts_with("HTTP/1.1 200 OK"), "{h1}");
        let st1: InteractiveGuiState = serde_json::from_str(&b1).unwrap();
        assert_eq!(st1.state_rev, 1);

        let (h2, b2) = post_action(r#"{"action":"pause"}"#);
        assert!(h2.starts_with("HTTP/1.1 200 OK"), "{h2}");
        let st2: InteractiveGuiState = serde_json::from_str(&b2).unwrap();
        assert_eq!(st2.state_rev, 2);

        let (h3, b3) = post_action(r#"{"action":"stop"}"#);
        assert!(h3.starts_with("HTTP/1.1 200 OK"), "{h3}");
        let st3: InteractiveGuiState = serde_json::from_str(&b3).unwrap();
        assert_eq!(st3.state_rev, 3);

        // Failed action also increments state_rev and returns it in the error JSON.
        let (h4, b4) = post_action(r#"{"action":"seek","step":999}"#);
        assert!(h4.starts_with("HTTP/1.1 400 Bad Request"), "{h4}");
        let err_json: serde_json::Value = serde_json::from_str(&b4).unwrap();
        assert_eq!(err_json["state_rev"].as_u64(), Some(4));
        assert_eq!(
            err_json["operation_status"]["phase"].as_str(),
            Some("failed")
        );

        // Subsequent GET /api/state reflects the latest state_rev without incrementing it.
        let st_after = get_state();
        assert_eq!(st_after.state_rev, 4);

        stop.store(true, Ordering::Release);
        server_thread.join().unwrap();

        assert!(INTERACTIVE_GUI_HTML.contains("let lastAppliedStateRev = 0;"));
        assert!(INTERACTIVE_GUI_HTML.contains("if (data.state_rev < lastAppliedStateRev) return;"));
        assert!(INTERACTIVE_GUI_HTML.contains("lastAppliedStateRev = data.state_rev;"));
    }
}
