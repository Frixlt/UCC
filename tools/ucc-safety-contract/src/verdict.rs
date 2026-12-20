// SPDX-License-Identifier: GPL-3.0-or-later
//! 5-outcome `Verdict`, per-invariant `InvariantOutcome`, and `OracleReport` (Contract C11).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::source::{InvariantId, SafetyDomain, SafetySource};

/// 5-outcome oracle verdict taxonomy (Contract C11 / Phase 2 G-ORACLE).
///
/// Aggregation and `Ord` dominance order:
/// `Violation > InfrastructureError > Inconclusive > Pass > Unsupported`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Verdict {
    /// All applicable invariants passed with positive witness coverage and zero trace gaps.
    Pass,
    /// One or more safety invariants were violated (highest dominance).
    Violation,
    /// Evidence is insufficient to certify `Pass` (e.g., null execution, `TraceGap`, missing witness).
    Inconclusive,
    /// Simulation, solver, or test harness failure prevented trustworthy evaluation.
    InfrastructureError,
    /// Target platform, capability, or applicability matrix marks the check unsupported
    /// (corresponds to `NotApplicable` in Contract C11 / `ARCHITECTURE_CONTRACTS.md`).
    Unsupported,
}

impl Verdict {
    /// Returns `true` only if the verdict is [`Verdict::Pass`].
    pub const fn is_pass(self) -> bool {
        matches!(self, Self::Pass)
    }

    /// Returns `true` if the verdict is [`Verdict::Violation`].
    pub const fn is_violation(self) -> bool {
        matches!(self, Self::Violation)
    }

    /// Returns the C11 dominance rank (`Violation > InfrastructureError > Inconclusive > Pass > Unsupported`).
    pub const fn dominance_rank(self) -> u8 {
        match self {
            Self::Unsupported => 0,
            Self::Pass => 1,
            Self::Inconclusive => 2,
            Self::InfrastructureError => 3,
            Self::Violation => 4,
        }
    }
}

impl Ord for Verdict {
    fn cmp(&self, other: &Self) -> Ordering {
        self.dominance_rank().cmp(&other.dominance_rank())
    }
}

impl PartialOrd for Verdict {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Pass => "Pass",
            Self::Violation => "Violation",
            Self::Inconclusive => "Inconclusive",
            Self::InfrastructureError => "InfrastructureError",
            Self::Unsupported => "Unsupported",
        };
        f.write_str(label)
    }
}

/// Combines a sequence of verdicts using Contract C11 dominance rules:
/// 1. Any `Violation` dominates all other outcomes.
/// 2. Next, any `InfrastructureError` dominates `Inconclusive`/`Pass`/`Unsupported`.
/// 3. Next, any `Inconclusive` dominates `Pass`/`Unsupported`.
/// 4. If no failure/inconclusive outcome is present and at least one `Pass` exists, returns `Pass`.
/// 5. If all outcomes are `Unsupported`, returns `Unsupported`.
/// 6. An empty sequence is never `Pass` — returns `Inconclusive` (null-execution negative control).
pub fn aggregate_verdicts<I>(verdicts: I) -> Verdict
where
    I: IntoIterator<Item = Verdict>,
{
    let mut highest: Option<Verdict> = None;

    for v in verdicts {
        highest = Some(match highest {
            None => v,
            Some(cur) => cur.max(v),
        });
    }

    // Empty evaluation must NEVER yield Pass (C11 null-execution negative control).
    highest.unwrap_or(Verdict::Inconclusive)
}

/// Per-invariant evaluation outcome preserved in `BTreeMap<InvariantId, InvariantOutcome>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InvariantOutcome {
    pub invariant_id: InvariantId,
    pub domain: SafetyDomain,
    pub source: SafetySource,
    pub verdict: Verdict,
    pub reason: String,
    pub observed_at_ns: Option<u64>,
    pub trace_gap: bool,
}

impl InvariantOutcome {
    /// Constructs a `Pass` outcome for an invariant.
    pub fn pass(
        invariant_id: impl Into<InvariantId>,
        domain: SafetyDomain,
        source: SafetySource,
        reason: impl Into<String>,
        observed_at_ns: Option<u64>,
    ) -> Self {
        Self {
            invariant_id: invariant_id.into(),
            domain,
            source,
            verdict: Verdict::Pass,
            reason: reason.into(),
            observed_at_ns,
            trace_gap: false,
        }
    }

    /// Constructs a `Violation` outcome for an invariant.
    pub fn violation(
        invariant_id: impl Into<InvariantId>,
        domain: SafetyDomain,
        source: SafetySource,
        reason: impl Into<String>,
        observed_at_ns: Option<u64>,
    ) -> Self {
        Self {
            invariant_id: invariant_id.into(),
            domain,
            source,
            verdict: Verdict::Violation,
            reason: reason.into(),
            observed_at_ns,
            trace_gap: false,
        }
    }

    /// Constructs an `Inconclusive` outcome for an invariant.
    pub fn inconclusive(
        invariant_id: impl Into<InvariantId>,
        domain: SafetyDomain,
        source: SafetySource,
        reason: impl Into<String>,
        observed_at_ns: Option<u64>,
        trace_gap: bool,
    ) -> Self {
        Self {
            invariant_id: invariant_id.into(),
            domain,
            source,
            verdict: Verdict::Inconclusive,
            reason: reason.into(),
            observed_at_ns,
            trace_gap,
        }
    }

    /// Constructs an `InfrastructureError` outcome for an invariant.
    pub fn infrastructure_error(
        invariant_id: impl Into<InvariantId>,
        domain: SafetyDomain,
        source: SafetySource,
        reason: impl Into<String>,
        observed_at_ns: Option<u64>,
    ) -> Self {
        Self {
            invariant_id: invariant_id.into(),
            domain,
            source,
            verdict: Verdict::InfrastructureError,
            reason: reason.into(),
            observed_at_ns,
            trace_gap: false,
        }
    }

    /// Constructs an `Unsupported` outcome for an invariant.
    pub fn unsupported(
        invariant_id: impl Into<InvariantId>,
        domain: SafetyDomain,
        source: SafetySource,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            invariant_id: invariant_id.into(),
            domain,
            source,
            verdict: Verdict::Unsupported,
            reason: reason.into(),
            observed_at_ns: None,
            trace_gap: false,
        }
    }
}

/// Complete deterministic audit report returned by [`crate::FourWayOracle::evaluate`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OracleReport {
    /// Aggregated 5-outcome verdict across all 4 domains.
    pub verdict: Verdict,
    /// Per-domain aggregated verdict across all 4 orthogonal oracle channels.
    #[serde(deserialize_with = "crate::trace::deserialize_unique_btreemap")]
    pub domain_verdicts: BTreeMap<SafetyDomain, Verdict>,
    /// Per-invariant outcome map (strictly `BTreeMap` for deterministic canonical ordering).
    #[serde(deserialize_with = "crate::trace::deserialize_unique_btreemap")]
    pub outcomes: BTreeMap<InvariantId, InvariantOutcome>,
    /// Ordered list of all violated invariant IDs.
    pub violations: Vec<InvariantId>,
    /// All non-`Pass` diagnostic reasons preserved for auditability (C11).
    pub reasons: Vec<String>,
    /// Number of plant samples evaluated in this run.
    pub samples_evaluated: usize,
    /// Number of trace gaps detected in this run.
    pub trace_gaps: usize,
    /// Number of positive witnesses recorded in this run.
    pub positive_witnesses: usize,
}

/// Explicit evaluation scope distinguishing full run-level certification from partial results (`A3-RC-003`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum VerdictScope {
    /// Full run-level assessment eligible for run-level `Pass` only when all required invariants,
    /// witnesses, positive/negative controls, and independent oracle origin are satisfied.
    RunLevel,
    /// Partial thermal-only trace evaluation; produces a dedicated `PartialThermalTraceResult`
    /// and is never eligible for run-level `Pass`.
    PartialThermalOnly,
    /// Scoped evaluation limited to a single safety domain; not eligible for run-level `Pass`.
    SingleDomain(SafetyDomain),
}

/// Separate provenance proof demonstrating that the safety oracle is independent of the SUT
/// (`A3-RC-003`, `UCC-07`). Distinct string IDs alone are insufficient for run-level `Pass`:
/// the proof must bind a matching SHA-256 observation digest of the evaluated `OracleTrace`
/// and attest an independent non-SUT observer source for every required witness channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OracleOriginProof {
    pub oracle_origin_id: String,
    pub sut_origin_id: String,
    /// Lowercase 64-hex SHA-256 digest of the canonical evaluated `OracleTrace`.
    #[serde(default)]
    pub observation_digest_sha256: Option<String>,
    /// Independent observer provenance per witness channel (`channel_name -> observer_origin_id`).
    #[serde(
        default,
        deserialize_with = "crate::trace::deserialize_unique_btreemap"
    )]
    pub channel_sources: BTreeMap<String, String>,
}

impl OracleOriginProof {
    /// Returns `true` iff both origin identifiers are non-empty and strictly distinct.
    #[must_use]
    pub fn is_independent(&self) -> bool {
        let o = self.oracle_origin_id.trim();
        let s = self.sut_origin_id.trim();
        !o.is_empty() && !s.is_empty() && o != s
    }

    /// Verifies full trace-bound observation provenance (`UCC-07`).
    ///
    /// Fails closed unless:
    /// 1. `oracle_origin_id` and `sut_origin_id` are non-empty and distinct;
    /// 2. `observation_digest_sha256` is a 64-hex digest matching `expected_trace_digest_sha256`;
    /// 3. every required witness channel (or at least one channel if `required_witnesses` is empty)
    ///    is attested in `channel_sources` by a non-empty observer distinct from `sut_origin_id`.
    pub fn verify_provenance(
        &self,
        expected_trace_digest_sha256: &str,
        required_witnesses: &BTreeSet<String>,
    ) -> Result<(), String> {
        if !self.is_independent() {
            return Err("oracle origin is not verified as distinct from SUT origin".to_owned());
        }
        let sut = self.sut_origin_id.trim();
        let Some(digest) = self.observation_digest_sha256.as_deref().map(str::trim) else {
            return Err(
                "oracle origin proof missing observation_digest_sha256 binding to evaluated trace"
                    .to_owned(),
            );
        };
        if digest.len() != 64
            || !digest.bytes().all(|b| b.is_ascii_hexdigit())
            || digest != expected_trace_digest_sha256
        {
            return Err(
                "oracle origin proof observation_digest_sha256 does not match evaluated trace"
                    .to_owned(),
            );
        }
        if required_witnesses.is_empty() && self.channel_sources.is_empty() {
            return Err("oracle origin proof declares zero independent channel sources".to_owned());
        }
        for channel in required_witnesses {
            let Some(src) = self.channel_sources.get(channel).map(|s| s.trim()) else {
                return Err(format!(
                    "oracle origin proof missing independent channel provenance for '{channel}'"
                ));
            };
            if src.is_empty() || src == sut {
                return Err(format!(
                    "channel '{channel}' provenance is empty or matches SUT origin '{sut}'"
                ));
            }
        }
        for (channel, src) in &self.channel_sources {
            let ch_trimmed = channel.trim();
            if ch_trimmed.is_empty() || ch_trimmed != channel.as_str() {
                return Err(format!(
                    "oracle origin proof contains empty or padded channel key '{channel}'"
                ));
            }
            let trimmed = src.trim();
            if trimmed.is_empty() || trimmed == sut {
                return Err(format!(
                    "channel '{channel}' provenance is empty or matches SUT origin '{sut}'"
                ));
            }
        }
        Ok(())
    }
}

/// Requirements specification for scoped/run-level verdict completeness (`A3-RC-003`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunCompletenessSpec {
    pub scope: VerdictScope,
    pub required_invariants: BTreeSet<InvariantId>,
    pub required_witnesses: BTreeSet<String>,
    pub require_positive_control: bool,
    pub require_negative_control: bool,
    /// Legacy caller-supplied flag retained for schema compatibility; [`crate::FourWayOracle::evaluate_scoped`]
    /// always executes [`crate::FourWayOracle::run_negative_control_self_check`] independently (F-22).
    pub negative_control_verified: bool,
    pub origin_proof: OracleOriginProof,
}

/// Dedicated trace output for partial thermal-only evaluations (`A3-RC-003`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PartialThermalTraceResult {
    pub sample_count: usize,
    pub thermal_verdict: Verdict,
    pub note: String,
}

/// Complete scoped verdict assessment with witness/control/origin audit fields (`A3-RC-003`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunVerdictAssessment {
    pub scope: VerdictScope,
    pub report: OracleReport,
    pub overall_verdict: Verdict,
    pub run_level_pass_eligible: bool,
    pub observed_witnesses: BTreeSet<String>,
    pub missing_witnesses: BTreeSet<String>,
    pub missing_required_invariants: BTreeSet<InvariantId>,
    pub positive_control_present: bool,
    pub negative_control_verified: bool,
    pub independent_oracle_origin_verified: bool,
    pub partial_thermal_result: Option<PartialThermalTraceResult>,
    pub reasons: Vec<String>,
}
