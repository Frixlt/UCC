// SPDX-License-Identifier: GPL-3.0-or-later
//! Canonical `WorldSnapshot` (schema v2) with all 10 mandatory sections and FIPS-180-4 SHA-256 digest
//! (Master Plan §2.5 / P0-04 / Contract C09).
//!
//! All associative maps use `BTreeMap`/`BTreeSet` (0 `HashMap`/`HashSet`), guaranteeing
//! deterministic sorted-key canonical JSON encoding and bit-exact SHA-256 across runs.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use crate::controller::ControllerState;
use crate::fault::FaultState;
use crate::math::{canonicalize_f64, digest_to_hex, DetRng, Sha256Hasher};
use crate::plant::{AdversarialPlantEnvelope, PLANT_SNAPSHOT_RESOURCE_KEY};
use crate::ports::{ExecutionState, HardwareState, PersistenceState, ResourceKey};
use crate::scheduler::SchedulerState;
use crate::solver::Verdict;
use crate::trace::BlackBoxRingBuffer;

fn legacy_plant_resource_key() -> &'static ResourceKey {
    static KEY: OnceLock<ResourceKey> = OnceLock::new();
    KEY.get_or_init(|| ResourceKey::Custom(PLANT_SNAPSHOT_RESOURCE_KEY.to_owned()))
}

/// Legacy partial snapshot schema version supported strictly for read-only inspection / migration.
pub const WORLD_SNAPSHOT_LEGACY_SCHEMA_VERSION: u32 = 1;

/// Schema version embedded in every complete `WorldSnapshot` checkpoint (A3-RC-001).
pub const WORLD_SNAPSHOT_SCHEMA_VERSION: u32 = 2;

/// Completeness classification of a deserialized [`WorldSnapshot`] (A3-RC-001).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum CheckpointCompleteness {
    /// Full v2 checkpoint containing validated plant, scheduler, clock, fault, and replay states.
    Complete,
    /// Legacy v1 partial snapshot suitable only for inspection or migration, never deterministic continuation.
    LegacyPartial { missing_sections: Vec<String> },
}

/// Result of inspecting a snapshot JSON payload via [`WorldSnapshot::inspect_json`].
#[derive(Debug, Clone, PartialEq)]
pub struct SnapshotInspection {
    pub snapshot: WorldSnapshot,
    pub completeness: CheckpointCompleteness,
    pub continuation_allowed: bool,
}

/// Active session and deterministic PRNG lineage stored in `WorldSnapshot::session_state`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionState {
    pub seed: u64,
    pub scenario_id: String,
    #[serde(deserialize_with = "crate::math::deserialize_unique_btreemap")]
    pub active_principals: BTreeMap<String, u64>,
    #[serde(deserialize_with = "crate::math::deserialize_unique_btreemap")]
    pub rng_streams: BTreeMap<String, DetRng>,
}

/// Oracle invariant audit state stored in `WorldSnapshot::oracle_state`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OracleState {
    pub verdict: Verdict,
    pub audits_performed: u64,
    #[serde(
        serialize_with = "crate::math::serialize_canonical_f64",
        deserialize_with = "crate::math::deserialize_canonical_f64"
    )]
    pub observed_max_temp_c: f64,
    #[serde(deserialize_with = "crate::math::deserialize_unique_btreemap")]
    pub invariant_outcomes: BTreeMap<String, String>,
}

impl Default for OracleState {
    fn default() -> Self {
        Self {
            verdict: Verdict::Inconclusive {
                reason: "no oracle audits performed".to_owned(),
            },
            audits_performed: 0,
            observed_max_temp_c: 0.0,
            invariant_outcomes: BTreeMap::new(),
        }
    }
}

/// Hard pre-parse byte ceiling for [`WorldSnapshot::from_json`] (HA3-10 / HA3-11).
pub const MAX_SNAPSHOT_JSON_BYTES: usize = 8 * 1024 * 1024;

/// Unified canonical Mode A `WorldSnapshot` checkpoint (P0-04 / C09 / A3-RC-001).
///
/// Schema v2 embeds `plant_state` and `replay_state` as first-class mandatory sections.
/// Both fields carry `#[serde(default)]` strictly so legacy v1 partial snapshots can be
/// loaded through [`WorldSnapshot::inspect_json`] with an explicit
/// [`CheckpointCompleteness::LegacyPartial`] status; [`WorldSnapshot::from_json`] and
/// `SimRuntime::try_restore` fail closed unless all sections are present and validated.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorldSnapshot {
    pub schema_version: u32,
    pub hardware_state: HardwareState,
    pub controller_state: ControllerState,
    pub scheduler_state: SchedulerState,
    pub execution_state: ExecutionState,
    pub persistence_state: PersistenceState,
    pub fault_state: FaultState,
    pub session_state: SessionState,
    pub oracle_state: OracleState,
    #[serde(default)]
    pub plant_state: Option<AdversarialPlantEnvelope>,
    #[serde(default)]
    pub replay_state: Option<BlackBoxRingBuffer>,
}

impl WorldSnapshot {
    /// Serializes the snapshot to canonical UTF-8 JSON bytes (sorted `BTreeMap` keys).
    pub fn canonical_bytes(&self) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec(self)
    }

    /// Fallibly computes the raw 32-byte FIPS-180-4 SHA-256 digest directly via streaming
    /// `serde_json::to_writer` through a zero-allocation stack buffer.
    pub fn try_digest_sha256(&self) -> Result<[u8; 32], serde_json::Error> {
        struct StackBufferedSha256<'a> {
            hasher: &'a mut Sha256Hasher,
            buf: [u8; 1024],
            len: usize,
        }
        impl StackBufferedSha256<'_> {
            #[inline(never)]
            fn flush_buf(&mut self) {
                if self.len > 0 {
                    self.hasher.update(&self.buf[..self.len]);
                    self.len = 0;
                }
            }
        }
        impl std::io::Write for StackBufferedSha256<'_> {
            #[inline]
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.write_all(data)?;
                Ok(data.len())
            }
            #[inline(always)]
            fn write_all(&mut self, data: &[u8]) -> std::io::Result<()> {
                let avail = self.buf.len() - self.len;
                if data.len() <= avail {
                    self.buf[self.len..self.len + data.len()].copy_from_slice(data);
                    self.len += data.len();
                    return Ok(());
                }
                self.flush_buf();
                if data.len() >= self.buf.len() {
                    self.hasher.update(data);
                } else {
                    self.buf[..data.len()].copy_from_slice(data);
                    self.len = data.len();
                }
                Ok(())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.flush_buf();
                Ok(())
            }
        }

        let mut hasher = Sha256Hasher::new();
        {
            let mut buffered = StackBufferedSha256 {
                hasher: &mut hasher,
                buf: [0u8; 1024],
                len: 0,
            };
            serde_json::to_writer(&mut buffered, self)?;
            buffered.flush_buf();
        }
        Ok(hasher.finalize())
    }

    /// Computes the raw 32-byte FIPS-180-4 SHA-256 digest directly via streaming `serde_json::to_writer`
    /// without allocating an intermediate JSON `Vec<u8>` and without panicking.
    pub fn digest_sha256(&self) -> [u8; 32] {
        match self.try_digest_sha256() {
            Ok(digest) => digest,
            Err(err) => {
                let mut hasher = Sha256Hasher::new();
                hasher.update(b"__WORLD_SNAPSHOT_SERIALIZE_ERROR__:");
                hasher.update(err.to_string().as_bytes());
                hasher.finalize()
            }
        }
    }

    /// Computes the lowercase 64-character hex SHA-256 digest of the canonical snapshot.
    pub fn digest_sha256_hex(&self) -> String {
        digest_to_hex(&self.digest_sha256())
    }

    /// Validates that this snapshot is a complete v2 checkpoint eligible for deterministic
    /// continuation (`SimRuntime::try_restore`). Fails closed on legacy v1 snapshots, missing
    /// `plant_state` or `replay_state`, conflicting legacy embedded plant keys, invalid plant
    /// parameters/temperatures, duplicate scheduler keys, or invalid fault state.
    pub fn validate_complete(&self) -> Result<(), String> {
        if self.schema_version != WORLD_SNAPSHOT_SCHEMA_VERSION {
            return Err(format!(
                "unsupported WorldSnapshot schema_version {} for deterministic continuation (expected {WORLD_SNAPSHOT_SCHEMA_VERSION}; use inspect_json for legacy v{WORLD_SNAPSHOT_LEGACY_SCHEMA_VERSION} inspection)",
                self.schema_version
            ));
        }
        if self
            .hardware_state
            .resources
            .contains_key(legacy_plant_resource_key())
        {
            return Err(format!(
                "v{WORLD_SNAPSHOT_SCHEMA_VERSION} WorldSnapshot must not carry legacy embedded resource key {PLANT_SNAPSHOT_RESOURCE_KEY}"
            ));
        }
        let plant = self.plant_state.as_ref().ok_or_else(|| {
            "incomplete WorldSnapshot: missing mandatory plant_state section".to_owned()
        })?;
        if self.replay_state.is_none() {
            return Err(
                "incomplete WorldSnapshot: missing mandatory replay_state section".to_owned(),
            );
        }
        self.scheduler_state.validate()?;
        self.fault_state.validate()?;
        if self.execution_state.pending_ops.len() > self.execution_state.max_in_flight {
            return Err(
                "invalid execution_state in WorldSnapshot: pending_ops exceeds max_in_flight"
                    .to_owned(),
            );
        }
        for (&op_id, op) in &self.execution_state.pending_ops {
            if op_id >= self.execution_state.next_op_id {
                return Err(
                    "invalid execution_state in WorldSnapshot: pending_ops contains op_id >= next_op_id"
                        .to_owned(),
                );
            }
            if op_id != op.op_id {
                return Err(format!(
                    "invalid execution_state in WorldSnapshot: map key {op_id} != op.op_id {}",
                    op.op_id
                ));
            }
        }
        if self.persistence_state.records.len() > 4_096 {
            return Err(
                "invalid persistence_state in WorldSnapshot: records exceeds 4096 cap".to_owned(),
            );
        }
        for win in self.persistence_state.records.windows(2) {
            if win[1].seq <= win[0].seq {
                return Err(
                    "invalid persistence_state in WorldSnapshot: non-monotonic journal seq"
                        .to_owned(),
                );
            }
        }
        if self.controller_state.last_tx_entries.len() > 1_024 {
            return Err(
                "invalid controller_state in WorldSnapshot: last_tx_entries exceeds 1024 cap"
                    .to_owned(),
            );
        }
        if self.controller_state.drifted_resources.len() > 1_024 {
            return Err(
                "invalid controller_state in WorldSnapshot: drifted_resources exceeds 1024 cap"
                    .to_owned(),
            );
        }
        if let crate::solver::Verdict::Violation { reasons } = &self.oracle_state.verdict {
            if reasons.len() > crate::runtime::SimRuntime::MAX_VIOLATION_REASONS {
                return Err(format!(
                    "invalid oracle_state in WorldSnapshot: Violation.reasons exceeds {} cap",
                    crate::runtime::SimRuntime::MAX_VIOLATION_REASONS
                ));
            }
        }
        plant
            .validate_state(&self.scheduler_state.solver)
            .map_err(|e| format!("invalid plant_state in WorldSnapshot: {e}"))?;
        if !self.hardware_state.cpu_temp_c.is_finite()
            || !self.hardware_state.ambient_temp_c.is_finite()
            || !self.hardware_state.r_th_base.is_finite()
            || self.hardware_state.r_th_base <= 0.0
            || !self.hardware_state.c_th.is_finite()
            || self.hardware_state.c_th <= 0.0
        {
            return Err("invalid hardware_state thermal values in WorldSnapshot".to_owned());
        }
        if !self.oracle_state.observed_max_temp_c.is_finite() {
            return Err("invalid oracle_state.observed_max_temp_c in WorldSnapshot".to_owned());
        }
        if !plant.cpu_temp_c.is_finite()
            || !plant.gpu_temp_c.is_finite()
            || !plant.heatsink_temp_c.is_finite()
            || !plant.ambient_temp_c.is_finite()
            || !plant.cpu_power_w.is_finite()
            || plant.cpu_power_w < 0.0
            || !plant.gpu_power_w.is_finite()
            || plant.gpu_power_w < 0.0
            || !plant.dust_resistance_multiplier.is_finite()
            || plant.dust_resistance_multiplier < 1.0
            || plant.fan_duty_pct > 100
            || plant.pump_duty_pct > 100
        {
            return Err("invalid plant_state runtime values in WorldSnapshot".to_owned());
        }
        for (key, profile) in &plant.active_profiles {
            if key != profile.kind_key() {
                return Err(format!(
                    "mismatched plant_state.active_profiles key '{key}' for profile '{}'",
                    profile.kind_key()
                ));
            }
            let valid = match profile {
                crate::plant::AdversarialProfile::Nominal => false,
                crate::plant::AdversarialProfile::FanStuckZero => plant.fan_stuck_zero,
                crate::plant::AdversarialProfile::PumpFailure => plant.pump_failed,
                crate::plant::AdversarialProfile::WorstCaseAmbient { ambient_temp_c } => {
                    ambient_temp_c.is_finite()
                        && canonicalize_f64(*ambient_temp_c).to_bits()
                            == canonicalize_f64(plant.ambient_temp_c).to_bits()
                }
                crate::plant::AdversarialProfile::DustCloggedHeatsink {
                    resistance_multiplier,
                } => {
                    resistance_multiplier.is_finite()
                        && *resistance_multiplier >= 1.0
                        && canonicalize_f64(*resistance_multiplier).to_bits()
                            == canonicalize_f64(plant.dust_resistance_multiplier).to_bits()
                }
                crate::plant::AdversarialProfile::SuddenLoadStep {
                    cpu_power_w,
                    gpu_power_w,
                } => {
                    cpu_power_w.is_finite()
                        && *cpu_power_w >= 0.0
                        && gpu_power_w.is_finite()
                        && *gpu_power_w >= 0.0
                        && canonicalize_f64(*cpu_power_w).to_bits()
                            == canonicalize_f64(plant.cpu_power_w).to_bits()
                        && canonicalize_f64(*gpu_power_w).to_bits()
                            == canonicalize_f64(plant.gpu_power_w).to_bits()
                }
            };
            if !valid {
                return Err(format!(
                    "invalid plant_state.active_profiles entry '{key}' in WorldSnapshot"
                ));
            }
        }
        Ok(())
    }

    /// Parses and inspects a snapshot JSON payload, explicitly supporting legacy v1 partial
    /// snapshots for read-only inspection or migration with an honest
    /// [`CheckpointCompleteness::LegacyPartial`] status (`continuation_allowed = false`).
    pub fn inspect_json(raw: &str) -> Result<SnapshotInspection, String> {
        if raw.len() > MAX_SNAPSHOT_JSON_BYTES {
            return Err(format!(
                "WorldSnapshot JSON payload {} bytes exceeds ceiling {MAX_SNAPSHOT_JSON_BYTES} bytes",
                raw.len()
            ));
        }
        let snap: Self = serde_json::from_str(raw)
            .map_err(|e| format!("WorldSnapshot deserialization failed: {e}"))?;
        match snap.schema_version {
            WORLD_SNAPSHOT_SCHEMA_VERSION => {
                match snap.validate_complete() {
                    Ok(()) => Ok(SnapshotInspection {
                        snapshot: snap,
                        completeness: CheckpointCompleteness::Complete,
                        continuation_allowed: true,
                    }),
                    Err(ref err)
                        if matches!(
                            snap.oracle_state.verdict,
                            crate::Verdict::InfrastructureError { .. }
                                | crate::Verdict::Violation { .. }
                        ) =>
                    {
                        // Postmortem v2 snapshot (e.g. SolverNonConvergence/NaN): inspectable
                        // read-only, never eligible for deterministic continuation (R6-P3-2).
                        Ok(SnapshotInspection {
                            snapshot: snap,
                            completeness: CheckpointCompleteness::LegacyPartial {
                                missing_sections: vec![format!("postmortem_invalid_state: {err}")],
                            },
                            continuation_allowed: false,
                        })
                    }
                    Err(err) => Err(err),
                }
            }
            WORLD_SNAPSHOT_LEGACY_SCHEMA_VERSION => {
                snap.scheduler_state.validate()?;
                snap.fault_state.validate()?;
                let mut missing = Vec::new();
                let has_legacy_plant = snap
                    .hardware_state
                    .resources
                    .contains_key(legacy_plant_resource_key());
                if snap.plant_state.is_none() && !has_legacy_plant {
                    missing.push("plant_state".to_owned());
                } else if snap.plant_state.is_none() {
                    missing.push("plant_state(first_class_v2)".to_owned());
                }
                if snap.replay_state.is_none() {
                    missing.push("replay_state".to_owned());
                }
                Ok(SnapshotInspection {
                    snapshot: snap,
                    completeness: CheckpointCompleteness::LegacyPartial {
                        missing_sections: missing,
                    },
                    continuation_allowed: false,
                })
            }
            other => Err(format!(
                "unsupported WorldSnapshot schema_version {other} (expected {WORLD_SNAPSHOT_SCHEMA_VERSION} or legacy {WORLD_SNAPSHOT_LEGACY_SCHEMA_VERSION})"
            )),
        }
    }

    /// Parses and schema-checks a complete v2 canonical JSON [`WorldSnapshot`] with a pre-parse
    /// byte cap and strict unknown-field rejection (`#[serde(deny_unknown_fields)]`).
    pub fn from_json(raw: &str) -> Result<Self, String> {
        if raw.len() > MAX_SNAPSHOT_JSON_BYTES {
            return Err(format!(
                "WorldSnapshot JSON payload {} bytes exceeds ceiling {MAX_SNAPSHOT_JSON_BYTES} bytes",
                raw.len()
            ));
        }
        let snap: Self = serde_json::from_str(raw)
            .map_err(|e| format!("WorldSnapshot deserialization failed: {e}"))?;
        snap.validate_complete()?;
        Ok(snap)
    }
}

#[cfg(test)]
mod tests {
    use crate::plant::AdversarialProfile;
    use crate::runtime::SimRuntime;

    #[test]
    fn validate_complete_rejects_nominal_and_desynced_active_profiles() {
        let rt = SimRuntime::new(17, "snapshot-test");
        let mut snap_nominal = rt.snapshot();
        snap_nominal
            .plant_state
            .as_mut()
            .expect("plant_state")
            .active_profiles
            .insert("nominal".to_owned(), AdversarialProfile::Nominal);
        assert!(snap_nominal.validate_complete().is_err());

        let mut snap_fan_desync = rt.snapshot();
        let plant = snap_fan_desync.plant_state.as_mut().expect("plant_state");
        plant.fan_stuck_zero = false;
        plant.active_profiles.insert(
            "fan_stuck_zero".to_owned(),
            AdversarialProfile::FanStuckZero,
        );
        assert!(snap_fan_desync.validate_complete().is_err());

        let mut snap_ambient_desync = rt.snapshot();
        let plant = snap_ambient_desync
            .plant_state
            .as_mut()
            .expect("plant_state");
        plant.ambient_temp_c = 25.0;
        plant.active_profiles.insert(
            "worst_case_ambient".to_owned(),
            AdversarialProfile::WorstCaseAmbient {
                ambient_temp_c: 45.0,
            },
        );
        assert!(snap_ambient_desync.validate_complete().is_err());
    }

    #[test]
    fn rc_a3_14_duplicate_json_keys_rejected_across_runtime_maps() {
        let rt = SimRuntime::new(42, "dup-key-test");
        let base_json = serde_json::to_string(&rt.snapshot()).expect("serialize snapshot");

        // 1. SessionState::active_principals duplicate key
        let mut v: serde_json::Value = serde_json::from_str(&base_json).expect("parse");
        v["session_state"]["active_principals"] = serde_json::json!({});
        let raw = serde_json::to_string(&v).expect("stringify");
        let dup = raw.replace(
            r#""active_principals":{}"#,
            r#""active_principals":{"gui":1,"gui":2}"#,
        );
        let err = super::WorldSnapshot::from_json(&dup)
            .expect_err("duplicate active_principals key must fail closed");
        assert!(err.contains("duplicate key"), "unexpected error: {err}");

        // 2. OracleState::invariant_outcomes duplicate key
        let mut v2: serde_json::Value = serde_json::from_str(&base_json).expect("parse");
        v2["oracle_state"]["invariant_outcomes"] = serde_json::json!({});
        let raw2 = serde_json::to_string(&v2).expect("stringify");
        let dup2 = raw2.replace(
            r#""invariant_outcomes":{}"#,
            r#""invariant_outcomes":{"SAFE-HW-001":"Violation","SAFE-HW-001":"Pass"}"#,
        );
        let err2 = super::WorldSnapshot::from_json(&dup2)
            .expect_err("duplicate invariant_outcomes key must fail closed");
        assert!(err2.contains("duplicate key"), "unexpected error: {err2}");

        // 3. SchedulerState::source_seqs duplicate key
        let mut v3: serde_json::Value = serde_json::from_str(&base_json).expect("parse");
        v3["scheduler_state"]["source_seqs"] = serde_json::json!({});
        let raw3 = serde_json::to_string(&v3).expect("stringify");
        let dup3 = raw3.replace(r#""source_seqs":{}"#, r#""source_seqs":{"1":10,"1":20}"#);
        let err3 = super::WorldSnapshot::from_json(&dup3)
            .expect_err("duplicate source_seqs key must fail closed");
        assert!(err3.contains("duplicate key"), "unexpected error: {err3}");

        // 4. DifferentialReport::cohort_counts duplicate key
        let cohort_key = serde_json::to_string(&crate::diff_runner::DiffCohort::ExactMatch)
            .expect("serialize DiffCohort");
        let dup_diff = format!(
            r#"{{"results":[],"cohort_counts":{{{k}:1,{k}:2}},"passed":true}}"#,
            k = cohort_key
        );
        let err4 = serde_json::from_str::<crate::diff_runner::DifferentialReport>(&dup_diff)
            .expect_err("duplicate cohort_counts key must fail closed");
        assert!(
            err4.to_string().contains("duplicate key"),
            "unexpected error: {err4}"
        );
    }
}
