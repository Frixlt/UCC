// SPDX-License-Identifier: GPL-3.0-or-later
//! Interactive Simulation Stand session (`STAND.TUI`, `STAND.GUI`, `STAND.REPLAY`, `STAND.TIME-TRAVEL`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use ucc_sim_runtime::{
    AdversarialPlantEnvelope, AdversarialProfile, BackwardEulerSolver, FaultKind, FaultPoint,
    SimEventPayload, SimPhase, SimRuntime, Verdict, WorldSnapshot,
};

/// Errors produced by interactive Stand UI session operations.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum StandUiError {
    #[error("branch `{0}` already exists")]
    BranchAlreadyExists(String),
    #[error("unknown branch `{0}`")]
    UnknownBranch(String),
    #[error("invalid branch name `{0}`")]
    InvalidBranchName(String),
    #[error("timeline step {step} out of range (max {max_step})")]
    StepOutOfRange { step: usize, max_step: usize },
    #[error("snapshot restore failed: {0}")]
    RestoreFailed(String),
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
    pub snapshot_sha256: String,
    pub snapshot: WorldSnapshot,
    pub plant_snapshot: AdversarialPlantEnvelope,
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
    pub active_profiles: Vec<String>,
    pub snapshot_sha256: String,
}

#[derive(Debug, Clone)]
struct BranchHistory {
    frames: Vec<TimelineFrame>,
    cursor: usize,
}

/// Interactive Simulation Stand session supporting Replay/Seek, Time-Travel branching,
/// fault injection, and Inspector readouts on Linux and Windows.
pub struct StandSession {
    scenario_name: String,
    runtime: SimRuntime,
    plant: AdversarialPlantEnvelope,
    solver: BackwardEulerSolver,
    step_dt_ns: u64,
    cpu_power_w: f64,
    active_branch: String,
    branches: BTreeMap<String, BranchHistory>,
}

impl StandSession {
    /// Creates a new interactive Stand session initialized at step 0 on branch `"main"`.
    pub fn new(seed: u64, scenario_name: impl Into<String>) -> Self {
        let scenario_name = scenario_name.into();
        let runtime = SimRuntime::new(seed, scenario_name.clone());
        let plant = AdversarialPlantEnvelope::default();
        let initial_frame = Self::capture_frame(0, &runtime, &plant);
        let mut branches = BTreeMap::new();
        branches.insert(
            "main".to_string(),
            BranchHistory {
                frames: vec![initial_frame],
                cursor: 0,
            },
        );
        Self {
            scenario_name,
            runtime,
            plant,
            solver: BackwardEulerSolver::default(),
            step_dt_ns: 500_000_000, // 500 ms per interactive step
            cpu_power_w: 55.0,
            active_branch: "main".to_string(),
            branches,
        }
    }

    fn capture_frame(
        step_index: usize,
        runtime: &SimRuntime,
        plant: &AdversarialPlantEnvelope,
    ) -> TimelineFrame {
        let snapshot = runtime.snapshot();
        let digest = snapshot.digest_sha256_hex();
        let awake_ns = snapshot.scheduler_state.clock.awake.as_nanos();
        let boot_ns = snapshot.scheduler_state.clock.boot.boot_ns;
        TimelineFrame {
            step_index,
            awake_ns,
            boot_ns,
            cpu_temp_c: plant.cpu_temp_c,
            gpu_temp_c: plant.gpu_temp_c,
            heatsink_temp_c: plant.heatsink_temp_c,
            fan_duty_pct: f64::from(plant.fan_duty_pct),
            verdict: runtime.oracle.verdict.clone(),
            fired_faults: runtime.faults.fired_log().len(),
            snapshot_sha256: digest,
            snapshot,
            plant_snapshot: plant.clone(),
        }
    }

    /// Advances the active branch by one deterministic step (if cursor is at tail, simulates a new
    /// step; if cursor is rewound, replays the next recorded frame).
    pub fn step_forward(&mut self) -> Result<&TimelineFrame, StandUiError> {
        let branch = self
            .branches
            .get_mut(&self.active_branch)
            .expect("active branch must exist");
        if branch.cursor + 1 < branch.frames.len() {
            let next_idx = branch.cursor + 1;
            let snap = branch.frames[next_idx].snapshot.clone();
            let plant_snap = branch.frames[next_idx].plant_snapshot.clone();
            self.runtime = SimRuntime::try_restore(&snap)
                .map_err(|e| StandUiError::RestoreFailed(format!("{e:?}")))?;
            self.plant = plant_snap;
            branch.cursor = next_idx;
            return Ok(&branch.frames[next_idx]);
        }

        let target_t = self
            .runtime
            .snapshot()
            .scheduler_state
            .clock
            .awake
            .as_nanos()
            .saturating_add(self.step_dt_ns);
        let _ = self.runtime.schedule(
            target_t,
            SimPhase::PlantStep,
            0,
            1,
            SimEventPayload::ThermalPlantStep {
                dt_ns: self.step_dt_ns,
                power_w: self.cpu_power_w,
            },
        );
        let _ = self.runtime.schedule(
            target_t,
            SimPhase::SensorSample,
            0,
            2,
            SimEventPayload::SensorSample,
        );
        let _ = self.runtime.schedule(
            target_t,
            SimPhase::OracleAudit,
            0,
            3,
            SimEventPayload::OracleAudit,
        );
        let _ = self.runtime.run_until(target_t);
        let _ = self
            .plant
            .step_dt(&self.solver, self.step_dt_ns as f64 / 1e9);

        let next_idx = branch.frames.len();
        let frame = Self::capture_frame(next_idx, &self.runtime, &self.plant);
        branch.frames.push(frame);
        branch.cursor = next_idx;
        Ok(&branch.frames[next_idx])
    }

    /// Runs `count` consecutive forward steps on the active branch.
    pub fn run_steps(&mut self, count: usize) -> Result<(), StandUiError> {
        for _ in 0..count {
            self.step_forward()?;
        }
        Ok(())
    }

    /// Seeks to any recorded `step` index on the active branch, restoring bit-exact `WorldSnapshot`.
    pub fn seek_to_step(&mut self, step: usize) -> Result<&TimelineFrame, StandUiError> {
        let branch = self
            .branches
            .get_mut(&self.active_branch)
            .expect("active branch must exist");
        if step >= branch.frames.len() {
            return Err(StandUiError::StepOutOfRange {
                step,
                max_step: branch.frames.len().saturating_sub(1),
            });
        }
        let snap = branch.frames[step].snapshot.clone();
        let plant_snap = branch.frames[step].plant_snapshot.clone();
        self.runtime = SimRuntime::try_restore(&snap)
            .map_err(|e| StandUiError::RestoreFailed(format!("{e:?}")))?;
        self.plant = plant_snap;
        branch.cursor = step;
        Ok(&branch.frames[step])
    }

    /// Steps backward by one frame if not already at step 0.
    pub fn step_back(&mut self) -> Result<&TimelineFrame, StandUiError> {
        let cur = self.current_step();
        self.seek_to_step(cur.saturating_sub(1))
    }

    /// Forks a new Time-Travel branch starting from the current cursor position.
    pub fn create_branch(&mut self, name: impl Into<String>) -> Result<(), StandUiError> {
        let name = name.into();
        if name.trim().is_empty() || name.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(StandUiError::InvalidBranchName(name));
        }
        if self.branches.contains_key(&name) {
            return Err(StandUiError::BranchAlreadyExists(name));
        }
        let cur_branch = self
            .branches
            .get(&self.active_branch)
            .expect("active branch must exist");
        let forked_frames = cur_branch.frames[..=cur_branch.cursor].to_vec();
        let forked_cursor = forked_frames.len() - 1;
        self.branches.insert(
            name.clone(),
            BranchHistory {
                frames: forked_frames,
                cursor: forked_cursor,
            },
        );
        self.active_branch = name;
        Ok(())
    }

    /// Switches to an existing branch and restores its cursor snapshot bit-exactly.
    pub fn switch_branch(&mut self, name: &str) -> Result<&TimelineFrame, StandUiError> {
        if !self.branches.contains_key(name) {
            return Err(StandUiError::UnknownBranch(name.to_string()));
        }
        self.active_branch = name.to_string();
        let cursor = self.branches[name].cursor;
        self.seek_to_step(cursor)
    }

    /// Injects a causal fault rule into the live runtime.
    pub fn inject_fault(
        &mut self,
        target_resource: Option<String>,
        point: FaultPoint,
        kind: FaultKind,
        max_fires: Option<u32>,
    ) {
        self.runtime
            .faults
            .add_rule(target_resource, point, kind, max_fires);
    }

    /// Applies an adversarial thermal profile to the plant model.
    pub fn apply_adversarial_profile(&mut self, profile: AdversarialProfile) {
        self.plant.apply_profile(profile);
    }

    /// Current cursor index on the active branch.
    pub fn current_step(&self) -> usize {
        self.branches[&self.active_branch].cursor
    }

    /// All recorded frames on the active branch.
    pub fn active_frames(&self) -> &[TimelineFrame] {
        &self.branches[&self.active_branch].frames
    }

    /// Returns the structured read-only [`InspectorView`] for TUI/GUI rendering.
    pub fn inspector_view(&self) -> InspectorView {
        let branch = &self.branches[&self.active_branch];
        let frame = &branch.frames[branch.cursor];
        InspectorView {
            scenario_name: self.scenario_name.clone(),
            active_branch: self.active_branch.clone(),
            branch_names: self.branches.keys().cloned().collect(),
            current_step: branch.cursor,
            total_steps: branch.frames.len(),
            awake_ns: frame.awake_ns,
            boot_ns: frame.boot_ns,
            cpu_temp_c: frame.cpu_temp_c,
            gpu_temp_c: frame.gpu_temp_c,
            heatsink_temp_c: frame.heatsink_temp_c,
            fan_duty_pct: frame.fan_duty_pct,
            verdict: frame.verdict.clone(),
            fired_faults: frame.fired_faults,
            active_profiles: self.plant.active_profiles.keys().cloned().collect(),
            snapshot_sha256: frame.snapshot_sha256.clone(),
        }
    }
}
