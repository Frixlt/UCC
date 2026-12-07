// SPDX-License-Identifier: GPL-3.0-or-later
//! Canonical `WorldSnapshot` with all 8 mandatory sections and FIPS-180-4 SHA-256 digest
//! (Master Plan §2.5 / P0-04 / Contract C09).
//!
//! All associative maps use `BTreeMap`/`BTreeSet` (0 `HashMap`/`HashSet`), guaranteeing
//! deterministic sorted-key canonical JSON encoding and bit-exact SHA-256 across runs.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::controller::ControllerState;
use crate::fault::FaultState;
use crate::math::{digest_to_hex, DetRng, Sha256Hasher};
use crate::ports::{ExecutionState, HardwareState, PersistenceState};
use crate::scheduler::SchedulerState;
use crate::solver::Verdict;

/// Schema version embedded in every `WorldSnapshot` for forward/backward compatibility checks.
pub const WORLD_SNAPSHOT_SCHEMA_VERSION: u32 = 1;

/// Active session and deterministic PRNG lineage stored in `WorldSnapshot::session_state`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionState {
    pub seed: u64,
    pub scenario_id: String,
    pub active_principals: BTreeMap<String, u64>,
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

/// Unified canonical Mode A `WorldSnapshot` with all 8 mandatory sections (P0-04 / C09).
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
}

impl WorldSnapshot {
    /// Serializes the snapshot to canonical UTF-8 JSON bytes (sorted `BTreeMap` keys).
    pub fn canonical_bytes(&self) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec(self)
    }

    /// Computes the raw 32-byte FIPS-180-4 SHA-256 digest directly via streaming `serde_json::to_writer`
    /// without allocating an intermediate JSON `Vec<u8>`.
    pub fn digest_sha256(&self) -> [u8; 32] {
        let mut hasher = Sha256Hasher::new();
        serde_json::to_writer(&mut hasher, self)
            .expect("WorldSnapshot canonical serialization must not fail");
        hasher.finalize()
    }

    /// Computes the lowercase 64-character hex SHA-256 digest of the canonical snapshot.
    pub fn digest_sha256_hex(&self) -> String {
        digest_to_hex(&self.digest_sha256())
    }

    /// Parses and schema-checks a canonical JSON [`WorldSnapshot`] with a pre-parse byte cap
    /// and strict unknown-field rejection (`#[serde(deny_unknown_fields)]`).
    pub fn from_json(raw: &str) -> Result<Self, String> {
        if raw.len() > MAX_SNAPSHOT_JSON_BYTES {
            return Err(format!(
                "WorldSnapshot JSON payload {} bytes exceeds ceiling {MAX_SNAPSHOT_JSON_BYTES} bytes",
                raw.len()
            ));
        }
        let snap: Self = serde_json::from_str(raw)
            .map_err(|e| format!("WorldSnapshot deserialization failed: {e}"))?;
        if snap.schema_version != WORLD_SNAPSHOT_SCHEMA_VERSION {
            return Err(format!(
                "unsupported WorldSnapshot schema_version {} (expected {WORLD_SNAPSHOT_SCHEMA_VERSION})",
                snap.schema_version
            ));
        }
        snap.scheduler_state.validate()?;
        snap.fault_state.validate()?;
        Ok(snap)
    }
}
