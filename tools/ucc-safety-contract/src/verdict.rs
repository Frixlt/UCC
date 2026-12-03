// SPDX-License-Identifier: GPL-3.0-or-later
//! 5-outcome `Verdict`, per-invariant `InvariantOutcome`, and `OracleReport` (Contract C11).

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::source::{InvariantId, SafetyDomain, SafetySource};

/// 5-outcome oracle verdict taxonomy (Contract C11 / Phase 2 G-ORACLE).
///
/// Aggregation dominance order:
/// `Violation` > `InfrastructureError` > `Inconclusive` > `Pass` (with `Unsupported`
/// only when all applicable checks are `Unsupported` and no higher-dominance outcome occurred).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Verdict {
    /// All applicable invariants passed with positive witness coverage and zero trace gaps.
    Pass,
    /// One or more safety invariants were violated (highest dominance).
    Violation,
    /// Evidence is insufficient to certify `Pass` (e.g., null execution, `TraceGap`, missing witness).
    Inconclusive,
    /// Simulation, solver, or test harness failure prevented trustworthy evaluation.
    InfrastructureError,
    /// Target platform, capability, or applicability matrix marks the check unsupported.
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

    /// Returns the dominance rank used to combine two verdicts according to C11.
    ///
    /// Note: `Pass` vs `Unsupported` is handled specially in [`aggregate_verdicts`] so that
    /// a mix of `Pass` and `Unsupported` yields `Pass`, while all-`Unsupported` yields `Unsupported`.
    const fn failure_rank(self) -> u8 {
        match self {
            Self::Violation => 3,
            Self::InfrastructureError => 2,
            Self::Inconclusive => 1,
            Self::Pass | Self::Unsupported => 0,
        }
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
    let mut highest_failure: Option<Verdict> = None;
    let mut saw_pass = false;
    let mut saw_unsupported = false;

    for v in verdicts {
        match v {
            Verdict::Violation | Verdict::InfrastructureError | Verdict::Inconclusive => {
                let replace = match highest_failure {
                    None => true,
                    Some(cur) => v.failure_rank() > cur.failure_rank(),
                };
                if replace {
                    highest_failure = Some(v);
                }
            }
            Verdict::Pass => saw_pass = true,
            Verdict::Unsupported => saw_unsupported = true,
        }
    }

    if let Some(failure) = highest_failure {
        return failure;
    }
    if saw_pass {
        return Verdict::Pass;
    }
    if saw_unsupported {
        return Verdict::Unsupported;
    }
    // Empty evaluation must NEVER yield Pass (C11 null-execution negative control).
    Verdict::Inconclusive
}

/// Per-invariant evaluation outcome preserved in `BTreeMap<InvariantId, InvariantOutcome>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
pub struct OracleReport {
    /// Aggregated 5-outcome verdict across all 4 domains.
    pub verdict: Verdict,
    /// Per-domain aggregated verdict across all 4 orthogonal oracle channels.
    pub domain_verdicts: BTreeMap<SafetyDomain, Verdict>,
    /// Per-invariant outcome map (strictly `BTreeMap` for deterministic canonical ordering).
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
