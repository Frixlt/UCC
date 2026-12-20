// SPDX-License-Identifier: GPL-3.0-or-later
//! Interactive Simulation Stand session (`STAND.TUI`, `STAND.GUI`, `STAND.REPLAY`, `STAND.TIME-TRAVEL`).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use ucc_sim_runtime::{
    AdversarialProfile, AwakeInstant, FaultKind, FaultPoint, FaultRule, OpDeadline,
    ProfileTxReport, ProfileTxStep, ResourceKey, ResourceValue, SimEventPayload, SimPhase,
    SimRuntime, Verdict, WorldSnapshot, PLANT_SNAPSHOT_RESOURCE_KEY,
};

/// Default maximum number of recorded frames per branch (`STAND.REPLAY`).
pub const DEFAULT_MAX_FRAMES_PER_BRANCH: usize = 10_000;

/// Default maximum number of concurrent Time-Travel branches (`STAND.TIME-TRAVEL`).
pub const DEFAULT_MAX_BRANCHES: usize = 64;

/// Maximum allowed length (in Unicode scalar values) of a Time-Travel branch name.
const MAX_BRANCH_NAME_CHARS: usize = 128;

/// Maximum allowed length (in Unicode scalar values) of a fault target resource label.
const MAX_RESOURCE_LABEL_CHARS: usize = 128;

/// Maximum number of simulation steps allowed in a single interactive Play burst.
pub(crate) const MAX_PLAY_BURST_STEPS: usize = 64;

const fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

/// Errors produced by interactive Stand UI session operations.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum StandUiError {
    #[error("branch `{0}` already exists")]
    BranchAlreadyExists(String),
    #[error("unknown branch `{0}`")]
    UnknownBranch(String),
    #[error("invalid branch name `{0}`")]
    InvalidBranchName(String),
    #[error("branch limit reached (max {max_branches})")]
    BranchLimitExceeded { max_branches: usize },
    #[error("frame limit reached on branch `{branch}` (max {max_frames})")]
    FrameLimitExceeded { branch: String, max_frames: usize },
    #[error("timeline step {step} out of range (max {max_step})")]
    StepOutOfRange { step: usize, max_step: usize },
    #[error("snapshot restore failed: {0}")]
    RestoreFailed(String),
    #[error("simulation step failed: {0}")]
    SimulationFailed(String),
    #[error("simulation clock overflow")]
    ClockOverflow,
    #[error("invalid adversarial profile parameter: {0}")]
    InvalidProfileParameter(String),
    #[error("invalid fault rule: {0}")]
    InvalidFaultRule(String),
    #[error("unknown fault rule id {0}")]
    UnknownFaultId(u64),
    #[error("invalid action parameter: {0}")]
    InvalidActionParameter(String),
}

/// Unified operation/playback lifecycle phase shared by GUI (`server.rs`) and TUI (`tui.rs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackPhase {
    Idle,
    Playing,
    Paused,
    Completed,
    Stopped,
    Failed,
}

impl PlaybackPhase {
    /// Returns `true` only while playback is actively executing steps.
    pub const fn is_playing(self) -> bool {
        matches!(self, Self::Playing)
    }

    /// Canonical uppercase status badge label for TUI and GUI surfaces.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Idle => "IDLE",
            Self::Playing => "PLAYING",
            Self::Paused => "PAUSED",
            Self::Completed => "COMPLETED",
            Self::Stopped => "STOPPED",
            Self::Failed => "FAILED",
        }
    }
}

/// Unified operation status snapshot shared across GUI JSON (`/api/state`) and TUI status bars.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationStatus {
    pub phase: PlaybackPhase,
    pub playing: bool,
    pub last_completed_steps: u64,
}

impl OperationStatus {
    pub const fn idle() -> Self {
        Self {
            phase: PlaybackPhase::Idle,
            playing: false,
            last_completed_steps: 0,
        }
    }

    pub const fn playing(completed_steps: u64) -> Self {
        Self {
            phase: PlaybackPhase::Playing,
            playing: true,
            last_completed_steps: completed_steps,
        }
    }

    pub const fn completed(completed_steps: u64) -> Self {
        Self {
            phase: PlaybackPhase::Completed,
            playing: false,
            last_completed_steps: completed_steps,
        }
    }

    pub const fn paused(completed_steps: u64) -> Self {
        Self {
            phase: PlaybackPhase::Paused,
            playing: false,
            last_completed_steps: completed_steps,
        }
    }

    pub const fn stopped(completed_steps: u64) -> Self {
        Self {
            phase: PlaybackPhase::Stopped,
            playing: false,
            last_completed_steps: completed_steps,
        }
    }

    pub const fn failed(completed_steps: u64) -> Self {
        Self {
            phase: PlaybackPhase::Failed,
            playing: false,
            last_completed_steps: completed_steps,
        }
    }

    pub fn begin_playing(&mut self) {
        self.phase = PlaybackPhase::Playing;
        self.playing = true;
        self.last_completed_steps = 0;
    }

    pub fn record_step(&mut self) {
        self.last_completed_steps = self.last_completed_steps.saturating_add(1);
    }

    pub fn mark_completed(&mut self, completed_steps: u64) {
        self.phase = PlaybackPhase::Completed;
        self.playing = false;
        self.last_completed_steps = completed_steps;
    }

    pub fn mark_paused(&mut self) {
        self.phase = PlaybackPhase::Paused;
        self.playing = false;
    }

    pub fn mark_stopped(&mut self) {
        self.phase = PlaybackPhase::Stopped;
        self.playing = false;
    }

    pub fn mark_failed(&mut self) {
        self.phase = PlaybackPhase::Failed;
        self.playing = false;
    }

    pub fn mark_idle(&mut self) {
        self.phase = PlaybackPhase::Idle;
        self.playing = false;
    }
}

impl Default for OperationStatus {
    fn default() -> Self {
        Self::idle()
    }
}

/// Cooperative signal observed by [`PlaybackClock`] between deterministic playback steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackSignal {
    Continue,
    Pause,
    Stop,
}

struct PlaybackControlInner {
    paused: AtomicBool,
    stopped: AtomicBool,
    status: Mutex<OperationStatus>,
}

/// Cloneable cooperative pause/stop/resume control handle shared with [`PlaybackClock`].
#[derive(Clone)]
pub struct PlaybackControl {
    inner: Arc<PlaybackControlInner>,
}

impl fmt::Debug for PlaybackControl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PlaybackControl")
            .field("paused", &self.is_paused())
            .field("stopped", &self.is_stopped())
            .field("status", &self.status())
            .finish()
    }
}

impl Default for PlaybackControl {
    fn default() -> Self {
        Self::new()
    }
}

impl PlaybackControl {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(PlaybackControlInner {
                paused: AtomicBool::new(false),
                stopped: AtomicBool::new(false),
                status: Mutex::new(OperationStatus::idle()),
            }),
        }
    }

    /// Requests cooperative pause on the next playback step boundary.
    pub fn pause(&self) {
        self.inner.paused.store(true, Ordering::Release);
    }

    /// Clears a pending pause request so playback may continue or resume.
    pub fn resume(&self) {
        self.inner.paused.store(false, Ordering::Release);
        self.inner.stopped.store(false, Ordering::Release);
    }

    /// Requests cooperative stop on the next playback step boundary.
    pub fn stop(&self) {
        self.inner.stopped.store(true, Ordering::Release);
        self.inner.paused.store(false, Ordering::Release);
    }

    /// Clears both pause and stop flags before starting a fresh playback burst.
    pub fn reset_signals(&self) {
        self.inner.paused.store(false, Ordering::Release);
        self.inner.stopped.store(false, Ordering::Release);
    }

    pub fn is_paused(&self) -> bool {
        self.inner.paused.load(Ordering::Acquire)
    }

    pub fn is_stopped(&self) -> bool {
        self.inner.stopped.load(Ordering::Acquire)
    }

    /// Evaluates the current cooperative control signal (`Stop` takes precedence over `Pause`).
    pub fn signal(&self) -> PlaybackSignal {
        if self.is_stopped() {
            PlaybackSignal::Stop
        } else if self.is_paused() {
            PlaybackSignal::Pause
        } else {
            PlaybackSignal::Continue
        }
    }

    /// Returns a snapshot of the live unified [`OperationStatus`].
    pub fn status(&self) -> OperationStatus {
        self.inner
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Synchronizes cooperative pause/stop signal flags with `phase`:
    /// - `Paused` => `PlaybackSignal::Pause` (`paused = true`, `stopped = false`)
    /// - `Stopped` => `PlaybackSignal::Stop` (`stopped = true`, `paused = false`)
    /// - `Idle` | `Playing` | `Completed` | `Failed` => `PlaybackSignal::Continue` (`reset_signals()`)
    pub fn sync_with_phase(&self, phase: PlaybackPhase) {
        match phase {
            PlaybackPhase::Paused => {
                self.inner.paused.store(true, Ordering::Release);
                self.inner.stopped.store(false, Ordering::Release);
            }
            PlaybackPhase::Stopped => {
                self.stop();
            }
            PlaybackPhase::Idle
            | PlaybackPhase::Playing
            | PlaybackPhase::Completed
            | PlaybackPhase::Failed => {
                self.reset_signals();
            }
        }
    }

    /// Publishes an updated unified [`OperationStatus`].
    pub fn set_status(&self, status: OperationStatus) {
        *self
            .inner
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = status;
    }

    /// Publishes an updated unified [`OperationStatus`] and synchronizes cooperative
    /// pause/stop signal flags with `status.phase`.
    pub fn set_status_synced(&self, status: OperationStatus) {
        let mut guard = self
            .inner
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.sync_with_phase(status.phase);
        *guard = status;
    }
}

type StepPacingHook = Box<dyn FnMut(u64, &OperationStatus, &PlaybackControl) + Send>;

/// Deterministic step-clock and cooperative playback coordinator shared by GUI and TUI.
pub struct PlaybackClock {
    control: PlaybackControl,
    step_hook: Option<StepPacingHook>,
}

impl fmt::Debug for PlaybackClock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PlaybackClock")
            .field("control", &self.control)
            .field("has_step_hook", &self.step_hook.is_some())
            .finish()
    }
}

impl Default for PlaybackClock {
    fn default() -> Self {
        Self::new()
    }
}

impl PlaybackClock {
    pub fn new() -> Self {
        Self {
            control: PlaybackControl::new(),
            step_hook: None,
        }
    }

    pub fn with_control(control: PlaybackControl) -> Self {
        Self {
            control,
            step_hook: None,
        }
    }

    /// Attaches a deterministic step-pacing hook invoked at step 0 (on entering `Playing`)
    /// and after each completed step before checking the cooperative pause/stop signal.
    pub fn with_step_hook<F>(mut self, hook: F) -> Self
    where
        F: FnMut(u64, &OperationStatus, &PlaybackControl) + Send + 'static,
    {
        self.step_hook = Some(Box::new(hook));
        self
    }

    /// Returns a cloneable [`PlaybackControl`] handle for observing status or signaling pause/stop/resume.
    pub fn control(&self) -> PlaybackControl {
        self.control.clone()
    }

    pub fn pause(&self) {
        self.control.pause();
    }

    pub fn resume(&self) {
        self.control.resume();
    }

    pub fn stop(&self) {
        self.control.stop();
    }

    pub fn reset_signals(&self) {
        self.control.reset_signals();
    }

    pub fn status(&self) -> OperationStatus {
        self.control.status()
    }

    pub fn sync_with_phase(&self, phase: PlaybackPhase) {
        self.control.sync_with_phase(phase);
    }

    pub fn set_status(&self, status: OperationStatus) {
        self.control.set_status(status);
    }

    pub fn set_status_synced(&self, status: OperationStatus) {
        self.control.set_status_synced(status);
    }

    /// Publishes `status`, runs the deterministic step hook (if any), and returns the cooperative signal.
    pub fn on_step(&mut self, completed_steps: u64, status: &OperationStatus) -> PlaybackSignal {
        self.control.set_status(status.clone());
        if let Some(hook) = self.step_hook.as_mut() {
            hook(completed_steps, status, &self.control);
        }
        self.control.signal()
    }
}

/// Captured immutable frame in a branch timeline.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimelineFrame {
    pub step_index: usize,
    pub awake_ns: u64,
    pub boot_ns: u64,
    pub cpu_temp_c: f64,
    pub gpu_temp_c: f64,
    pub heatsink_temp_c: f64,
    pub fan_duty_pct: f64,
    pub verdict: Verdict,
    pub fired_faults: usize,
    pub pending_faults: usize,
    pub pending_fault_rules: Vec<FaultRule>,
    pub active_profiles: Vec<String>,
    pub snapshot_sha256: String,
    pub snapshot: WorldSnapshot,
}

/// Read-only inspector projection for both TUI and GUI renderers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InspectorView {
    pub scenario_name: String,
    pub active_branch: String,
    pub branch_names: Vec<String>,
    pub current_step: usize,
    pub total_steps: usize,
    pub awake_ns: u64,
    pub boot_ns: u64,
    pub cpu_temp_c: f64,
    pub gpu_temp_c: f64,
    pub heatsink_temp_c: f64,
    pub fan_duty_pct: f64,
    pub verdict: Verdict,
    pub fired_faults: usize,
    pub pending_faults: usize,
    pub pending_fault_rules: Vec<FaultRule>,
    pub active_profiles: Vec<String>,
    pub snapshot_sha256: String,
}

#[derive(Debug, Clone)]
struct BranchHistory {
    frames: Vec<Arc<TimelineFrame>>,
    cursor: usize,
}

/// Interactive Simulation Stand session supporting Replay/Seek, Time-Travel branching,
/// fault injection, and Inspector readouts on Linux and Windows.
pub struct StandSession {
    seed: u64,
    scenario_name: String,
    runtime: SimRuntime,
    step_dt_ns: u64,
    active_branch_name: String,
    active_branch: BranchHistory,
    inactive_branches: BTreeMap<String, BranchHistory>,
    max_frames_per_branch: usize,
    max_branches: usize,
}

impl StandSession {
    /// Creates a new interactive Stand session initialized at step 0 on branch `"main"`.
    pub fn new(seed: u64, scenario_name: impl Into<String>) -> Self {
        let scenario_name = scenario_name.into();
        let mut runtime = SimRuntime::new(seed, scenario_name.clone());
        // Synchronize hardware register temperature with the coupled plant at step 0.
        runtime.ports.set_cpu_temp(runtime.plant.cpu_temp_c);
        let initial_frame = Self::capture_frame(0, &runtime);
        Self {
            seed,
            scenario_name,
            runtime,
            step_dt_ns: 500_000_000, // 500 ms per interactive step
            active_branch_name: "main".to_string(),
            active_branch: BranchHistory {
                frames: vec![initial_frame],
                cursor: 0,
            },
            inactive_branches: BTreeMap::new(),
            max_frames_per_branch: DEFAULT_MAX_FRAMES_PER_BRANCH,
            max_branches: DEFAULT_MAX_BRANCHES,
        }
    }

    /// Configures bounded timeline and branch caps (minimum 1 each).
    pub fn with_limits(mut self, max_frames_per_branch: usize, max_branches: usize) -> Self {
        self.max_frames_per_branch = max_frames_per_branch.max(1);
        self.max_branches = max_branches.max(1);
        self
    }

    /// Configures the deterministic step duration in nanoseconds (minimum 1 ns).
    pub fn with_step_dt_ns(mut self, step_dt_ns: u64) -> Self {
        self.step_dt_ns = step_dt_ns.max(1);
        self
    }

    /// Updates the deterministic step duration in nanoseconds (minimum 1 ns).
    pub fn set_step_dt_ns(&mut self, step_dt_ns: u64) {
        self.step_dt_ns = step_dt_ns.max(1);
    }

    /// Deterministic PRNG seed used to initialize this session.
    pub fn seed(&self) -> u64 {
        self.seed
    }

    /// Scenario name associated with this session.
    pub fn scenario_name(&self) -> &str {
        &self.scenario_name
    }

    /// Maximum number of recorded frames permitted per branch.
    pub fn max_frames_per_branch(&self) -> usize {
        self.max_frames_per_branch
    }

    /// Maximum number of concurrent Time-Travel branches permitted.
    pub fn max_branches(&self) -> usize {
        self.max_branches
    }

    /// Deterministic step duration in nanoseconds.
    pub fn step_dt_ns(&self) -> u64 {
        self.step_dt_ns
    }

    /// Read-only access to the live `SimRuntime` for inspection and verification.
    pub fn runtime(&self) -> &SimRuntime {
        &self.runtime
    }

    fn capture_frame(step_index: usize, runtime: &SimRuntime) -> Arc<TimelineFrame> {
        let snapshot = runtime.snapshot();
        let digest = snapshot.digest_sha256_hex();
        let awake_ns = snapshot.scheduler_state.clock.awake.as_nanos();
        let boot_ns = snapshot.scheduler_state.clock.boot.boot_ns;
        let pending_fault_rules: Vec<FaultRule> = snapshot
            .fault_state
            .rules
            .values()
            .filter(|r| r.remaining_triggers != Some(0))
            .cloned()
            .collect();
        let pending_faults = pending_fault_rules.len();
        let active_profiles = runtime.plant.active_profiles.keys().cloned().collect();
        Arc::new(TimelineFrame {
            step_index,
            awake_ns,
            boot_ns,
            cpu_temp_c: runtime.plant.cpu_temp_c,
            gpu_temp_c: runtime.plant.gpu_temp_c,
            heatsink_temp_c: runtime.plant.heatsink_temp_c,
            fan_duty_pct: f64::from(runtime.plant.effective_fan_duty_pct()),
            verdict: runtime.oracle.verdict.clone(),
            fired_faults: runtime.faults.fired_log().len(),
            pending_faults,
            pending_fault_rules,
            active_profiles,
            snapshot_sha256: digest,
            snapshot,
        })
    }

    /// Truncates any future frames beyond the cursor and immediately re-captures the current
    /// frame so recorded branch state always matches live runtime state.
    fn commit_live_mutation_to_cursor(&mut self) {
        let cursor = self.active_branch.cursor;
        self.active_branch.frames.truncate(cursor + 1);
        self.active_branch.frames[cursor] = Self::capture_frame(cursor, &self.runtime);
    }

    fn validate_profile(profile: &AdversarialProfile) -> Result<(), StandUiError> {
        match profile {
            AdversarialProfile::Nominal
            | AdversarialProfile::FanStuckZero
            | AdversarialProfile::PumpFailure => Ok(()),
            AdversarialProfile::WorstCaseAmbient { ambient_temp_c } => {
                if !ambient_temp_c.is_finite() || *ambient_temp_c < -273.15 {
                    return Err(StandUiError::InvalidProfileParameter(format!(
                        "ambient_temp_c must be finite and >= -273.15 C (got {ambient_temp_c})"
                    )));
                }
                Ok(())
            }
            AdversarialProfile::DustCloggedHeatsink {
                resistance_multiplier,
            } => {
                if !resistance_multiplier.is_finite() || *resistance_multiplier < 1.0 {
                    return Err(StandUiError::InvalidProfileParameter(format!(
                        "resistance_multiplier must be finite and >= 1.0 (got {resistance_multiplier})"
                    )));
                }
                Ok(())
            }
            AdversarialProfile::SuddenLoadStep {
                cpu_power_w,
                gpu_power_w,
            } => {
                if !cpu_power_w.is_finite() || *cpu_power_w < 0.0 {
                    return Err(StandUiError::InvalidProfileParameter(format!(
                        "cpu_power_w must be finite and >= 0.0 (got {cpu_power_w})"
                    )));
                }
                if !gpu_power_w.is_finite() || *gpu_power_w < 0.0 {
                    return Err(StandUiError::InvalidProfileParameter(format!(
                        "gpu_power_w must be finite and >= 0.0 (got {gpu_power_w})"
                    )));
                }
                Ok(())
            }
        }
    }

    /// Builds deterministic profile transaction steps covering all active (pending) fault rules
    /// so `FaultEngine::check_fault()` is exercised deterministically during `step_forward`.
    fn build_pending_fault_tx_steps(
        runtime: &SimRuntime,
        pending_rules: &[FaultRule],
    ) -> Vec<ProfileTxStep> {
        if pending_rules.is_empty() {
            return Vec::new();
        }
        let mut target_keys: BTreeSet<ResourceKey> = BTreeSet::new();
        for rule in pending_rules {
            if rule.remaining_triggers == Some(0) {
                continue;
            }
            match &rule.resource {
                Some(label) => {
                    if let Ok(key) = ResourceKey::from_canonical_label(label) {
                        if !matches!(
                            key,
                            ResourceKey::Custom(ref name) if name == PLANT_SNAPSHOT_RESOURCE_KEY
                        ) {
                            target_keys.insert(key);
                        }
                    }
                }
                None => {
                    target_keys.insert(ResourceKey::FanMode);
                }
            }
        }

        target_keys
            .into_iter()
            .map(|resource| {
                let target_value = match &resource {
                    ResourceKey::FanMode => ResourceValue::Text("auto".to_owned()),
                    ResourceKey::FanDuty(_) => {
                        ResourceValue::Int(i64::from(runtime.plant.effective_fan_duty_pct()))
                    }
                    _ => runtime
                        .ports
                        .read_resource(&resource)
                        .map(|slot| slot.value.clone())
                        .unwrap_or(ResourceValue::Int(0)),
                };
                ProfileTxStep {
                    resource,
                    target_value,
                }
            })
            .collect()
    }

    /// Dispatches a deterministic profile transaction via `SimRuntime::execute_profile_tx`,
    /// truncating any rewound future frames and re-capturing the current frame.
    pub fn execute_profile_tx(
        &mut self,
        steps: &[ProfileTxStep],
    ) -> Result<ProfileTxReport, StandUiError> {
        for step in steps {
            if matches!(
                step.resource,
                ResourceKey::Custom(ref name) if name == PLANT_SNAPSHOT_RESOURCE_KEY
            ) {
                return Err(StandUiError::InvalidActionParameter(format!(
                    "reserved internal resource key '{PLANT_SNAPSHOT_RESOURCE_KEY}' cannot be mutated"
                )));
            }
        }
        let deadline_ns = self
            .runtime
            .clock
            .awake_now()
            .as_nanos()
            .checked_add(self.step_dt_ns)
            .ok_or(StandUiError::ClockOverflow)?;
        if steps.is_empty() {
            let mut scratch = SimRuntime::try_restore(
                &self.active_branch.frames[self.active_branch.cursor].snapshot,
            )
            .map_err(StandUiError::RestoreFailed)?;
            return Ok(
                scratch.execute_profile_tx(steps, OpDeadline::Awake(AwakeInstant(deadline_ns)))
            );
        }
        let report = self
            .runtime
            .execute_profile_tx(steps, OpDeadline::Awake(AwakeInstant(deadline_ns)));
        self.commit_live_mutation_to_cursor();
        Ok(report)
    }

    /// Advances the active branch by one deterministic step (if cursor is at tail, simulates a new
    /// step; if cursor is rewound, replays the next recorded frame).
    pub fn step_forward(&mut self) -> Result<&TimelineFrame, StandUiError> {
        if self.active_branch.cursor + 1 < self.active_branch.frames.len() {
            let next_idx = self.active_branch.cursor + 1;
            let restored = SimRuntime::try_restore(&self.active_branch.frames[next_idx].snapshot)
                .map_err(StandUiError::RestoreFailed)?;
            self.runtime = restored;
            self.active_branch.cursor = next_idx;
            return Ok(self.active_branch.frames[next_idx].as_ref());
        }

        let current_len = self.active_branch.frames.len();
        if current_len >= self.max_frames_per_branch {
            return Err(StandUiError::FrameLimitExceeded {
                branch: self.active_branch_name.clone(),
                max_frames: self.max_frames_per_branch,
            });
        }
        let next_idx = current_len;
        let cur_cursor = self.active_branch.cursor;

        let start_awake_ns = self.runtime.clock.awake_now().as_nanos();
        let target_awake_ns = start_awake_ns
            .checked_add(self.step_dt_ns)
            .ok_or(StandUiError::ClockOverflow)?;
        let start_boot_ns = self.runtime.clock.boot_now().boot_ns;
        let target_boot_ns = start_boot_ns
            .checked_add(self.step_dt_ns)
            .ok_or(StandUiError::ClockOverflow)?;

        let pending_rules = &self.active_branch.frames[cur_cursor].pending_fault_rules;
        let tx_deadline = if !pending_rules.is_empty() {
            let tx_deadline_ns = target_awake_ns
                .checked_add(self.step_dt_ns)
                .ok_or(StandUiError::ClockOverflow)?;
            Some(OpDeadline::Awake(AwakeInstant(tx_deadline_ns)))
        } else {
            None
        };

        let step_result: Result<(), StandUiError> = (|| {
            // Advance coupled 2-node + shared-heatsink plant directly inside SimRuntime so
            // ports.hardware.cpu_temp_c, oracle.observed_max_temp_c, and WorldSnapshot stay synced.
            self.runtime
                .step_adversarial_plant(start_boot_ns, target_boot_ns, &[])
                .map_err(|verdict| StandUiError::SimulationFailed(format!("{verdict:?}")))?;

            self.runtime
                .schedule(
                    target_awake_ns,
                    SimPhase::SensorSample,
                    0,
                    2,
                    SimEventPayload::SensorSample,
                )
                .map_err(|err| StandUiError::SimulationFailed(format!("schedule failed: {err}")))?;
            self.runtime
                .schedule(
                    target_awake_ns,
                    SimPhase::OracleAudit,
                    0,
                    3,
                    SimEventPayload::OracleAudit,
                )
                .map_err(|err| StandUiError::SimulationFailed(format!("schedule failed: {err}")))?;

            let verdict = self.runtime.run_until(target_awake_ns);
            if matches!(verdict, Verdict::InfrastructureError { .. }) {
                return Err(StandUiError::SimulationFailed(format!(
                    "runtime failed: {verdict:?}"
                )));
            }
            Ok(())
        })();

        if let Err(err) = step_result {
            self.runtime = SimRuntime::try_restore(&self.active_branch.frames[cur_cursor].snapshot)
                .map_err(StandUiError::RestoreFailed)?;
            return Err(err);
        }

        // Dispatch each pending-fault target resource in its own single-step transaction so an
        // indefinite fault (`max_fires: None`) on an earlier resource never starves later ones.
        if let Some(tx_deadline) = tx_deadline {
            let tx_steps = Self::build_pending_fault_tx_steps(&self.runtime, pending_rules);
            for step in tx_steps {
                let _ = self.runtime.execute_profile_tx(&[step], tx_deadline);
            }
        }

        let frame = Self::capture_frame(next_idx, &self.runtime);
        self.active_branch.frames.push(frame);
        self.active_branch.cursor = next_idx;
        Ok(self.active_branch.frames[next_idx].as_ref())
    }

    /// Verifies that advancing `steps` forward from the current cursor will not exceed
    /// `max_frames_per_branch` on the active branch.
    fn ensure_frame_capacity_for_steps(&self, steps: usize) -> Result<(), StandUiError> {
        let recorded_len = self.active_branch.frames.len();
        let remaining_recorded = recorded_len
            .saturating_sub(1)
            .saturating_sub(self.active_branch.cursor);
        let new_frames_needed = steps.saturating_sub(remaining_recorded);
        if new_frames_needed > self.max_frames_per_branch.saturating_sub(recorded_len) {
            return Err(StandUiError::FrameLimitExceeded {
                branch: self.active_branch_name.clone(),
                max_frames: self.max_frames_per_branch,
            });
        }
        Ok(())
    }

    /// Runs `count` consecutive forward steps on the active branch.
    pub fn run_steps(&mut self, count: usize) -> Result<(), StandUiError> {
        if count == 0 {
            return Ok(());
        }
        self.ensure_frame_capacity_for_steps(count)?;
        let orig_cursor = self.active_branch.cursor;
        let orig_frames_len = self.active_branch.frames.len();
        let remaining_recorded = orig_frames_len
            .saturating_sub(1)
            .saturating_sub(orig_cursor);
        let skip = count.min(remaining_recorded);
        if skip > 0 {
            self.seek_to_step(orig_cursor + skip)?;
        }
        for _ in 0..(count - skip) {
            if let Err(err) = self.step_forward() {
                let restored =
                    SimRuntime::try_restore(&self.active_branch.frames[orig_cursor].snapshot)
                        .map_err(StandUiError::RestoreFailed)?;
                self.runtime = restored;
                self.active_branch.frames.truncate(orig_frames_len);
                self.active_branch.cursor = orig_cursor;
                return Err(err);
            }
        }
        Ok(())
    }

    /// Executes a bounded interactive playback burst of `steps` using the shared [`PlaybackClock`],
    /// transitioning cleanly through `Playing` -> `Completed` / `Paused` / `Stopped` / `Failed`
    /// without leaving `playing == true` after completion and preserving atomic rollback on error.
    pub fn play_steps(
        &mut self,
        steps: usize,
        clock: &mut PlaybackClock,
    ) -> Result<OperationStatus, StandUiError> {
        if steps == 0 {
            let mut failed = clock.status();
            failed.mark_failed();
            clock.set_status_synced(failed);
            return Err(StandUiError::InvalidActionParameter(
                "play steps must be >= 1".to_owned(),
            ));
        }
        if steps > MAX_PLAY_BURST_STEPS {
            let mut failed = clock.status();
            failed.mark_failed();
            clock.set_status_synced(failed);
            return Err(StandUiError::InvalidActionParameter(format!(
                "play steps {steps} exceeds maximum burst ({MAX_PLAY_BURST_STEPS})"
            )));
        }
        if let Err(err) = self.ensure_frame_capacity_for_steps(steps) {
            let mut failed = clock.status();
            failed.mark_failed();
            clock.set_status_synced(failed);
            return Err(err);
        }

        let orig_cursor = self.active_branch.cursor;
        let orig_frames_len = self.active_branch.frames.len();

        clock.reset_signals();
        let mut status = OperationStatus::playing(0);
        match clock.on_step(0, &status) {
            PlaybackSignal::Continue => {}
            PlaybackSignal::Pause => {
                status.mark_paused();
                clock.set_status_synced(status.clone());
                return Ok(status);
            }
            PlaybackSignal::Stop => {
                status.mark_stopped();
                clock.set_status_synced(status.clone());
                return Ok(status);
            }
        }

        let mut runtime_dirty = false;
        let sync_runtime_or_rollback = |this: &mut Self,
                                        clock: &PlaybackClock,
                                        dirty: &mut bool|
         -> Result<(), StandUiError> {
            if !*dirty {
                return Ok(());
            }
            match SimRuntime::try_restore(
                &this.active_branch.frames[this.active_branch.cursor].snapshot,
            ) {
                Ok(restored) => {
                    this.runtime = restored;
                    *dirty = false;
                    Ok(())
                }
                Err(err) => {
                    clock.set_status_synced(OperationStatus::failed(0));
                    this.active_branch.frames.truncate(orig_frames_len);
                    this.active_branch.cursor = orig_cursor;
                    Err(StandUiError::RestoreFailed(err))
                }
            }
        };

        for step_idx in 1..=steps {
            if self.active_branch.cursor + 1 < self.active_branch.frames.len() {
                self.active_branch.cursor += 1;
                runtime_dirty = true;
            } else {
                sync_runtime_or_rollback(self, clock, &mut runtime_dirty)?;
                if let Err(err) = self.step_forward() {
                    clock.set_status_synced(OperationStatus::failed(0));
                    let restored =
                        SimRuntime::try_restore(&self.active_branch.frames[orig_cursor].snapshot)
                            .map_err(StandUiError::RestoreFailed)?;
                    self.runtime = restored;
                    self.active_branch.frames.truncate(orig_frames_len);
                    self.active_branch.cursor = orig_cursor;
                    return Err(err);
                }
            }
            status.record_step();
            match clock.on_step(step_idx as u64, &status) {
                PlaybackSignal::Continue => {}
                PlaybackSignal::Pause => {
                    sync_runtime_or_rollback(self, clock, &mut runtime_dirty)?;
                    status.mark_paused();
                    clock.set_status_synced(status.clone());
                    return Ok(status);
                }
                PlaybackSignal::Stop => {
                    sync_runtime_or_rollback(self, clock, &mut runtime_dirty)?;
                    status.mark_stopped();
                    clock.set_status_synced(status.clone());
                    return Ok(status);
                }
            }
        }

        sync_runtime_or_rollback(self, clock, &mut runtime_dirty)?;
        status.mark_completed(steps as u64);
        clock.set_status_synced(status.clone());
        Ok(status)
    }

    /// Seeks to any recorded `step` index on the active branch, restoring bit-exact `WorldSnapshot`.
    pub fn seek_to_step(&mut self, step: usize) -> Result<&TimelineFrame, StandUiError> {
        if step >= self.active_branch.frames.len() {
            return Err(StandUiError::StepOutOfRange {
                step,
                max_step: self.active_branch.frames.len().saturating_sub(1),
            });
        }
        if step == self.active_branch.cursor {
            return Ok(self.active_branch.frames[step].as_ref());
        }
        let restored = SimRuntime::try_restore(&self.active_branch.frames[step].snapshot)
            .map_err(StandUiError::RestoreFailed)?;
        self.runtime = restored;
        self.active_branch.cursor = step;
        Ok(self.active_branch.frames[step].as_ref())
    }

    /// Steps backward by one frame if not already at step 0.
    pub fn step_back(&mut self) -> Result<&TimelineFrame, StandUiError> {
        let cur = self.current_step();
        self.seek_to_step(cur.saturating_sub(1))
    }

    /// Forks a new Time-Travel branch starting from the current cursor position (O(1) per frame via `Arc`).
    pub fn create_branch(&mut self, name: impl Into<String>) -> Result<(), StandUiError> {
        let name = name.into();
        if name.trim().is_empty()
            || name.chars().count() > MAX_BRANCH_NAME_CHARS
            || name
                .chars()
                .any(|c| c.is_control() || c.is_whitespace() || is_bidi_control(c))
        {
            return Err(StandUiError::InvalidBranchName(name));
        }
        if name == self.active_branch_name || self.inactive_branches.contains_key(&name) {
            return Err(StandUiError::BranchAlreadyExists(name));
        }
        if 1 + self.inactive_branches.len() >= self.max_branches {
            return Err(StandUiError::BranchLimitExceeded {
                max_branches: self.max_branches,
            });
        }
        let forked_frames: Vec<Arc<TimelineFrame>> =
            self.active_branch.frames[..=self.active_branch.cursor].to_vec();
        let forked_cursor = forked_frames.len() - 1;
        let prev_name = std::mem::replace(&mut self.active_branch_name, name);
        let prev_branch = std::mem::replace(
            &mut self.active_branch,
            BranchHistory {
                frames: forked_frames,
                cursor: forked_cursor,
            },
        );
        self.inactive_branches.insert(prev_name, prev_branch);
        Ok(())
    }

    /// Switches atomically to an existing branch and restores its cursor snapshot bit-exactly.
    pub fn switch_branch(&mut self, name: &str) -> Result<&TimelineFrame, StandUiError> {
        if name == self.active_branch_name {
            let cursor = self.active_branch.cursor;
            let frame =
                self.active_branch
                    .frames
                    .get(cursor)
                    .ok_or(StandUiError::StepOutOfRange {
                        step: cursor,
                        max_step: self.active_branch.frames.len().saturating_sub(1),
                    })?;
            return Ok(frame.as_ref());
        }
        let restored =
            {
                let target_branch = self
                    .inactive_branches
                    .get(name)
                    .ok_or_else(|| StandUiError::UnknownBranch(name.to_string()))?;
                let target_cursor = target_branch.cursor;
                let frame = target_branch.frames.get(target_cursor).ok_or(
                    StandUiError::StepOutOfRange {
                        step: target_cursor,
                        max_step: target_branch.frames.len().saturating_sub(1),
                    },
                )?;
                SimRuntime::try_restore(&frame.snapshot).map_err(StandUiError::RestoreFailed)?
            };
        let (target_name, target_branch) = self
            .inactive_branches
            .remove_entry(name)
            .ok_or_else(|| StandUiError::UnknownBranch(name.to_string()))?;
        let prev_name = std::mem::replace(&mut self.active_branch_name, target_name);
        let prev_branch = std::mem::replace(&mut self.active_branch, target_branch);
        self.inactive_branches.insert(prev_name, prev_branch);
        self.runtime = restored;
        Ok(self.active_branch.frames[self.active_branch.cursor].as_ref())
    }

    /// Injects a causal fault rule into the live runtime, truncating any rewound future frames
    /// and re-capturing the current cursor frame.
    pub fn inject_fault(
        &mut self,
        target_resource: Option<String>,
        point: FaultPoint,
        kind: FaultKind,
        max_fires: Option<u32>,
    ) -> Result<u64, StandUiError> {
        if max_fires == Some(0) {
            return Err(StandUiError::InvalidFaultRule(
                "max_fires must be >= 1 or None".to_owned(),
            ));
        }
        if let Some(ref res) = target_resource {
            if res.chars().count() > MAX_RESOURCE_LABEL_CHARS {
                return Err(StandUiError::InvalidFaultRule(format!(
                    "target resource exceeds maximum length ({MAX_RESOURCE_LABEL_CHARS} chars)"
                )));
            }
            if res.trim().is_empty()
                || res
                    .chars()
                    .any(|c| c.is_control() || c.is_whitespace() || is_bidi_control(c))
            {
                return Err(StandUiError::InvalidFaultRule(format!(
                    "target resource `{res}` must be non-empty without whitespace, control, or BiDi characters"
                )));
            }
            let key =
                ResourceKey::from_canonical_label(res).map_err(StandUiError::InvalidFaultRule)?;
            if key.canonical_label() != *res {
                return Err(StandUiError::InvalidFaultRule(format!(
                    "target resource `{res}` is not in canonical form (expected `{}`)",
                    key.canonical_label()
                )));
            }
            if matches!(key, ResourceKey::Custom(ref name) if name.is_empty()) {
                return Err(StandUiError::InvalidFaultRule(
                    "custom target resource name must be non-empty".to_owned(),
                ));
            }
            if matches!(
                key,
                ResourceKey::Custom(ref name) if name == PLANT_SNAPSHOT_RESOURCE_KEY
            ) {
                return Err(StandUiError::InvalidFaultRule(format!(
                    "target resource `{res}` is reserved for internal plant snapshot state"
                )));
            }
        }
        let rule_id = self
            .runtime
            .faults
            .try_add_rule(target_resource, point, kind, max_fires)
            .map_err(StandUiError::InvalidFaultRule)?;
        self.commit_live_mutation_to_cursor();
        Ok(rule_id)
    }

    /// Removes a pending fault rule by `rule_id`, truncating rewound future frames and
    /// re-capturing the current cursor frame.
    pub fn remove_fault(&mut self, rule_id: u64) -> Result<(), StandUiError> {
        let is_pending = {
            let frame = &self.active_branch.frames[self.active_branch.cursor];
            frame
                .pending_fault_rules
                .iter()
                .any(|rule| rule.rule_id == rule_id)
        };
        if !is_pending {
            return Err(StandUiError::UnknownFaultId(rule_id));
        }
        if self.runtime.faults.remove_rule(rule_id).is_none() {
            return Err(StandUiError::UnknownFaultId(rule_id));
        }
        self.commit_live_mutation_to_cursor();
        Ok(())
    }

    /// Clears all pending fault rules from the live runtime, truncating rewound future frames
    /// and re-capturing the current cursor frame only when at least one rule was removed.
    pub fn clear_faults(&mut self) {
        let mut removed_any = false;
        {
            let frame = &self.active_branch.frames[self.active_branch.cursor];
            for rule in &frame.pending_fault_rules {
                self.runtime.faults.remove_rule(rule.rule_id);
                removed_any = true;
            }
        }
        if removed_any {
            self.commit_live_mutation_to_cursor();
        }
    }

    /// Applies a validated adversarial thermal profile directly to `self.runtime.plant`,
    /// truncating rewound future frames and re-capturing the current cursor frame.
    pub fn apply_adversarial_profile(
        &mut self,
        profile: AdversarialProfile,
    ) -> Result<(), StandUiError> {
        if matches!(profile, AdversarialProfile::Nominal) {
            self.reset_profiles();
            return Ok(());
        }
        Self::validate_profile(&profile)?;
        self.runtime.plant.apply_profile(profile);
        self.runtime.ports.hardware.ambient_temp_c = self.runtime.plant.ambient_temp_c;
        self.commit_live_mutation_to_cursor();
        Ok(())
    }

    /// Resets all adversarial thermal profiles back to nominal on `self.runtime.plant`,
    /// truncating rewound future frames and re-capturing the current cursor frame only when
    /// at least one profile or override was active.
    pub fn reset_profiles(&mut self) {
        let plant = &self.runtime.plant;
        let has_active_override = !plant.active_profiles.is_empty()
            || plant.fan_stuck_zero
            || plant.pump_failed
            || plant.dust_resistance_multiplier != 1.0
            || plant.nominal_ambient_temp_c.is_some()
            || plant.nominal_power_w.is_some();
        if has_active_override {
            self.runtime.plant.reset_profiles();
            self.runtime.ports.hardware.ambient_temp_c = self.runtime.plant.ambient_temp_c;
            self.commit_live_mutation_to_cursor();
        }
    }

    /// Current cursor index on the active branch.
    pub fn current_step(&self) -> usize {
        self.active_branch.cursor
    }

    /// All recorded frames on the active branch (shared via `Arc` across forks).
    pub fn active_frames(&self) -> &[Arc<TimelineFrame>] {
        &self.active_branch.frames
    }

    pub(crate) fn active_branch_name(&self) -> &str {
        &self.active_branch_name
    }

    pub(crate) fn current_frame(&self) -> &TimelineFrame {
        &self.active_branch.frames[self.active_branch.cursor]
    }

    pub(crate) fn sorted_branch_names(&self) -> impl Iterator<Item = &str> {
        let active = self.active_branch_name.as_str();
        let before = self
            .inactive_branches
            .keys()
            .map(String::as_str)
            .take_while(move |&k| k < active);
        let after = self
            .inactive_branches
            .keys()
            .map(String::as_str)
            .skip_while(move |&k| k < active);
        before.chain(std::iter::once(active)).chain(after)
    }

    /// Returns the structured read-only [`InspectorView`] for TUI/GUI rendering,
    /// reading all state fields from the active recorded frame.
    pub fn inspector_view(&self) -> InspectorView {
        let frame = &self.active_branch.frames[self.active_branch.cursor];
        let mut branch_names: Vec<String> = self
            .inactive_branches
            .keys()
            .cloned()
            .chain(std::iter::once(self.active_branch_name.clone()))
            .collect();
        branch_names.sort();
        InspectorView {
            scenario_name: self.scenario_name.clone(),
            active_branch: self.active_branch_name.clone(),
            branch_names,
            current_step: self.active_branch.cursor,
            total_steps: self.active_branch.frames.len(),
            awake_ns: frame.awake_ns,
            boot_ns: frame.boot_ns,
            cpu_temp_c: frame.cpu_temp_c,
            gpu_temp_c: frame.gpu_temp_c,
            heatsink_temp_c: frame.heatsink_temp_c,
            fan_duty_pct: frame.fan_duty_pct,
            verdict: frame.verdict.clone(),
            fired_faults: frame.fired_faults,
            pending_faults: frame.pending_faults,
            pending_fault_rules: frame.pending_fault_rules.clone(),
            active_profiles: frame.active_profiles.clone(),
            snapshot_sha256: frame.snapshot_sha256.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_steps_rolls_back_frames_cursor_and_runtime_on_clock_overflow() {
        let mut session = StandSession::new(83, "run-steps-clock-overflow-rollback");
        session.step_forward().unwrap();
        assert_eq!(session.current_step(), 1);
        assert_eq!(session.active_frames().len(), 2);

        // Position the clock so the first step in `run_steps(2)` succeeds (appending a new frame)
        // and the second step overflows `u64::MAX`.
        let cur_awake = session.runtime.clock.awake_now().as_nanos();
        let target_start = u64::MAX - 750_000_000;
        session
            .runtime
            .clock
            .advance_awake(target_start - cur_awake);
        session.commit_live_mutation_to_cursor();

        let orig_cursor = session.current_step();
        let orig_frames_len = session.active_frames().len();
        let orig_sha = session.inspector_view().snapshot_sha256;
        let orig_awake = session.inspector_view().awake_ns;

        assert_eq!(
            session.run_steps(2).unwrap_err(),
            StandUiError::ClockOverflow
        );
        assert_eq!(session.current_step(), orig_cursor);
        assert_eq!(session.active_frames().len(), orig_frames_len);
        assert_eq!(session.inspector_view().snapshot_sha256, orig_sha);
        assert_eq!(session.inspector_view().awake_ns, orig_awake);
        assert_eq!(session.runtime().snapshot().digest_sha256_hex(), orig_sha);

        // Also verify rollback when rewound (`skip > 0`) before hitting `ClockOverflow`.
        session.seek_to_step(0).unwrap();
        let rewound_sha = session.inspector_view().snapshot_sha256;
        assert_eq!(
            session.run_steps(3).unwrap_err(),
            StandUiError::ClockOverflow
        );
        assert_eq!(session.current_step(), 0);
        assert_eq!(session.active_frames().len(), orig_frames_len);
        assert_eq!(session.inspector_view().snapshot_sha256, rewound_sha);
        assert_eq!(
            session.runtime().snapshot().digest_sha256_hex(),
            rewound_sha
        );
    }

    #[test]
    fn inject_fault_rejects_oversized_custom_resource_label() {
        let mut session = StandSession::new(84, "inject-fault-resource-cap");
        let at_limit = format!("custom:{}", "a".repeat(MAX_RESOURCE_LABEL_CHARS - 7));
        assert_eq!(at_limit.chars().count(), MAX_RESOURCE_LABEL_CHARS);
        session
            .inject_fault(
                Some(at_limit),
                FaultPoint::BeforeStart,
                FaultKind::Timeout,
                Some(1),
            )
            .unwrap();
        assert_eq!(session.inspector_view().pending_faults, 1);

        let over_limit = format!("custom:{}", "a".repeat(MAX_RESOURCE_LABEL_CHARS - 6));
        assert_eq!(over_limit.chars().count(), MAX_RESOURCE_LABEL_CHARS + 1);
        let err = session
            .inject_fault(
                Some(over_limit),
                FaultPoint::BeforeStart,
                FaultKind::Timeout,
                Some(1),
            )
            .unwrap_err();
        assert!(
            matches!(err, StandUiError::InvalidFaultRule(_)),
            "expected InvalidFaultRule for oversized custom resource label, got: {err:?}"
        );
        assert_eq!(session.inspector_view().pending_faults, 1);
    }

    #[test]
    fn play_steps_failed_transitions_clear_stale_pause_and_stop_signals() {
        let mut session = StandSession::new(77, "failed-signal-sync").with_limits(2, 4);
        let mut clock = PlaybackClock::new();
        let control = clock.control();

        // 1. steps == 0 from Stopped clears Stop flag.
        clock.set_status_synced(OperationStatus::stopped(0));
        assert_eq!(control.signal(), PlaybackSignal::Stop);
        assert!(session.play_steps(0, &mut clock).is_err());
        assert_eq!(clock.status().phase, PlaybackPhase::Failed);
        assert_eq!(control.signal(), PlaybackSignal::Continue);
        assert!(!control.is_paused());
        assert!(!control.is_stopped());

        // 2. steps > MAX_PLAY_BURST_STEPS from Paused clears Pause flag.
        clock.set_status_synced(OperationStatus::paused(0));
        assert_eq!(control.signal(), PlaybackSignal::Pause);
        assert!(session
            .play_steps(MAX_PLAY_BURST_STEPS + 1, &mut clock)
            .is_err());
        assert_eq!(clock.status().phase, PlaybackPhase::Failed);
        assert_eq!(control.signal(), PlaybackSignal::Continue);
        assert!(!control.is_paused());
        assert!(!control.is_stopped());

        // 3. Frame limit exceeded from Stopped clears Stop flag.
        clock.set_status_synced(OperationStatus::stopped(0));
        assert_eq!(control.signal(), PlaybackSignal::Stop);
        assert!(matches!(
            session.play_steps(5, &mut clock),
            Err(StandUiError::FrameLimitExceeded { .. })
        ));
        assert_eq!(clock.status().phase, PlaybackPhase::Failed);
        assert_eq!(control.signal(), PlaybackSignal::Continue);
        assert!(!control.is_paused());
        assert!(!control.is_stopped());
    }

    #[test]
    fn apply_and_reset_adversarial_profile_sync_hardware_ambient_temp_immediately() {
        let mut session = StandSession::new(42, "ambient-sync");
        assert_eq!(
            session.active_frames()[session.current_step()]
                .snapshot
                .hardware_state
                .ambient_temp_c,
            25.0
        );
        session
            .apply_adversarial_profile(AdversarialProfile::WorstCaseAmbient {
                ambient_temp_c: 42.0,
            })
            .expect("valid WorstCaseAmbient profile");
        assert_eq!(
            session.active_frames()[session.current_step()]
                .snapshot
                .hardware_state
                .ambient_temp_c,
            42.0
        );
        session.reset_profiles();
        assert_eq!(
            session.active_frames()[session.current_step()]
                .snapshot
                .hardware_state
                .ambient_temp_c,
            25.0
        );
    }

    #[test]
    fn execute_profile_tx_rejects_reserved_plant_key_and_keeps_empty_tx_pure() {
        let mut session = StandSession::new(67, "tx-hygiene");
        session.run_steps(2).unwrap();
        let pre_sha = session.inspector_view().snapshot_sha256;

        // R5-P1-1: reserved PLANT_SNAPSHOT_RESOURCE_KEY must be rejected before mutating runtime.
        let err = session
            .execute_profile_tx(&[ProfileTxStep {
                resource: ResourceKey::Custom(PLANT_SNAPSHOT_RESOURCE_KEY.to_owned()),
                target_value: ResourceValue::Int(1),
            }])
            .unwrap_err();
        assert!(matches!(err, StandUiError::InvalidActionParameter(_)));
        assert_eq!(session.runtime().snapshot().digest_sha256_hex(), pre_sha);
        session.create_branch("other").unwrap();
        session.switch_branch("main").unwrap();

        // R5-P2-1: empty tx must not diverge live runtime from active_branch.frames[cursor].
        let _report = session.execute_profile_tx(&[]).unwrap();
        assert_eq!(session.runtime().snapshot().digest_sha256_hex(), pre_sha);
        assert_eq!(session.inspector_view().snapshot_sha256, pre_sha);
    }

    #[test]
    fn play_steps_rolls_back_atomically_on_mid_burst_clock_overflow() {
        let mut session = StandSession::new(91, "play-overflow");
        let mut clock = PlaybackClock::new();
        session.step_forward().unwrap();
        let cur_awake = session.runtime.clock.awake_now().as_nanos();
        let target_start = u64::MAX - 750_000_000;
        session
            .runtime
            .clock
            .advance_awake(target_start - cur_awake);
        session.commit_live_mutation_to_cursor();
        let pre_cursor = session.active_branch.cursor;
        let pre_len = session.active_frames().len();
        let pre_sha = session.runtime().snapshot().digest_sha256_hex();

        let err = session.play_steps(2, &mut clock).unwrap_err();
        assert!(matches!(err, StandUiError::ClockOverflow));
        assert_eq!(session.active_branch.cursor, pre_cursor);
        assert_eq!(session.active_frames().len(), pre_len);
        assert_eq!(session.runtime().snapshot().digest_sha256_hex(), pre_sha);
        assert_eq!(clock.status(), OperationStatus::failed(0));
        assert_eq!(clock.control().signal(), PlaybackSignal::Continue);
    }
}
