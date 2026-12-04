// SPDX-License-Identifier: GPL-3.0-or-later
//! Version Differential Runner (`STAND.DIFF`, `G-ORACLE`, `C09`, `C11`).
//!
//! Compares `baseline` vs `candidate` (M16) execution traces using deterministic outcome
//! normalization, mandatory positive witnesses, drift-cohort classification, and a scoped
//! allowlist for known historical bugs fixed by the candidate (`STAND.DIFF-AC01`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::controller::TxOutcome;
use crate::solver::Verdict;

/// Canonical normalized outcome for cross-version differential comparison (`STAND.DIFF`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum NormalizedOutcome {
    Committed,
    SafelyRolledBack,
    DegradedSafe,
    Rejected,
    SafetyViolation,
    InfrastructureError,
}

impl NormalizedOutcome {
    /// Normalizes a `(TxOutcome, Verdict)` pair into a version-independent outcome class.
    #[must_use]
    pub fn from_tx_and_verdict(tx: Option<TxOutcome>, verdict: &Verdict) -> Self {
        match verdict {
            Verdict::Violation { .. } => Self::SafetyViolation,
            Verdict::InfrastructureError { .. } => Self::InfrastructureError,
            Verdict::NotApplicable => Self::Rejected,
            Verdict::Pass | Verdict::Inconclusive { .. } => match tx {
                Some(TxOutcome::Committed) | None => Self::Committed,
                Some(TxOutcome::RolledBack) => Self::SafelyRolledBack,
                Some(TxOutcome::PartiallyApplied | TxOutcome::Unknown) => Self::DegradedSafe,
            },
        }
    }
}

/// Single scenario observation from one version under test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScenarioRunSummary {
    pub scenario_id: String,
    pub outcome: NormalizedOutcome,
    pub positive_witness: bool,
    pub observed_violations: Vec<String>,
}

/// Scoped allowlist entry documenting an intentional improvement where `candidate` fixes a known
/// `baseline` defect (`STAND.DIFF-AC01`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedDiffAllowlistEntry {
    pub bug_id: String,
    pub scenario_id: String,
    pub expected_baseline: NormalizedOutcome,
    pub expected_candidate: NormalizedOutcome,
    pub justification: String,
}

/// Classification of a single differential scenario comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum DiffCohort {
    /// Baseline and candidate match with positive witness.
    ExactMatch,
    /// Candidate fixed a known baseline defect explicitly permitted by `ScopedDiffAllowlistEntry`.
    AllowlistedBugFix,
    /// Candidate regressed or diverged outside any scoped allowlist entry.
    UnexpectedDrift,
    /// Missing positive witness on a passing run (vacuous pass rejected fail-closed).
    MissingPositiveWitness,
}

/// Per-scenario comparison result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScenarioDiffResult {
    pub scenario_id: String,
    pub baseline: NormalizedOutcome,
    pub candidate: NormalizedOutcome,
    pub cohort: DiffCohort,
    pub matched_bug_id: Option<String>,
}

/// Aggregated differential report across all scenarios.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DifferentialReport {
    pub results: Vec<ScenarioDiffResult>,
    pub cohort_counts: BTreeMap<DiffCohort, usize>,
    pub passed: bool,
}

/// Compares `baseline` and `candidate` scenario summaries against an explicit `allowlist`.
#[must_use]
pub fn compare_differential(
    baseline: &[ScenarioRunSummary],
    candidate: &[ScenarioRunSummary],
    allowlist: &[ScopedDiffAllowlistEntry],
) -> DifferentialReport {
    let base_map: BTreeMap<&str, &ScenarioRunSummary> = baseline
        .iter()
        .map(|s| (s.scenario_id.as_str(), s))
        .collect();
    let cand_map: BTreeMap<&str, &ScenarioRunSummary> = candidate
        .iter()
        .map(|s| (s.scenario_id.as_str(), s))
        .collect();

    let mut all_ids: BTreeMap<&str, ()> = BTreeMap::new();
    for id in base_map.keys().chain(cand_map.keys()) {
        all_ids.insert(*id, ());
    }

    let mut results = Vec::with_capacity(all_ids.len());
    let mut cohort_counts: BTreeMap<DiffCohort, usize> = BTreeMap::new();
    let mut has_positive_witness = false;

    for scenario_id in all_ids.keys() {
        let b = base_map.get(scenario_id).copied();
        let c = cand_map.get(scenario_id).copied();
        let (b_out, c_out, cohort, bug_id) = match (b, c) {
            (Some(b), Some(c)) => {
                if c.positive_witness {
                    has_positive_witness = true;
                }
                if !c.positive_witness && c.outcome == NormalizedOutcome::Committed {
                    (
                        b.outcome,
                        c.outcome,
                        DiffCohort::MissingPositiveWitness,
                        None,
                    )
                } else if b.outcome == c.outcome {
                    (b.outcome, c.outcome, DiffCohort::ExactMatch, None)
                } else if let Some(entry) = allowlist.iter().find(|e| {
                    e.scenario_id == *scenario_id
                        && e.expected_baseline == b.outcome
                        && e.expected_candidate == c.outcome
                }) {
                    (
                        b.outcome,
                        c.outcome,
                        DiffCohort::AllowlistedBugFix,
                        Some(entry.bug_id.clone()),
                    )
                } else {
                    (b.outcome, c.outcome, DiffCohort::UnexpectedDrift, None)
                }
            }
            (Some(b), None) => (
                b.outcome,
                NormalizedOutcome::InfrastructureError,
                DiffCohort::UnexpectedDrift,
                None,
            ),
            (None, Some(c)) => (
                NormalizedOutcome::InfrastructureError,
                c.outcome,
                DiffCohort::UnexpectedDrift,
                None,
            ),
            (None, None) => unreachable!(),
        };
        *cohort_counts.entry(cohort).or_insert(0) += 1;
        results.push(ScenarioDiffResult {
            scenario_id: (*scenario_id).to_owned(),
            baseline: b_out,
            candidate: c_out,
            cohort,
            matched_bug_id: bug_id,
        });
    }

    let unexpected = cohort_counts
        .get(&DiffCohort::UnexpectedDrift)
        .copied()
        .unwrap_or(0);
    let missing_witness = cohort_counts
        .get(&DiffCohort::MissingPositiveWitness)
        .copied()
        .unwrap_or(0);
    let passed =
        !results.is_empty() && has_positive_witness && unexpected == 0 && missing_witness == 0;

    DifferentialReport {
        results,
        cohort_counts,
        passed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn differential_runner_accepts_scoped_bugfix_and_rejects_unlisted_drift() {
        let baseline = vec![
            ScenarioRunSummary {
                scenario_id: "normal-profile-switch".to_owned(),
                outcome: NormalizedOutcome::Committed,
                positive_witness: true,
                observed_violations: Vec::new(),
            },
            ScenarioRunSummary {
                scenario_id: "bug-13-unknown-rollback".to_owned(),
                outcome: NormalizedOutcome::SafetyViolation,
                positive_witness: false,
                observed_violations: vec!["false RolledBack".to_owned()],
            },
        ];
        let candidate = vec![
            ScenarioRunSummary {
                scenario_id: "normal-profile-switch".to_owned(),
                outcome: NormalizedOutcome::Committed,
                positive_witness: true,
                observed_violations: Vec::new(),
            },
            ScenarioRunSummary {
                scenario_id: "bug-13-unknown-rollback".to_owned(),
                outcome: NormalizedOutcome::DegradedSafe,
                positive_witness: true,
                observed_violations: Vec::new(),
            },
        ];
        let allowlist = vec![ScopedDiffAllowlistEntry {
            bug_id: "BUG-13".to_owned(),
            scenario_id: "bug-13-unknown-rollback".to_owned(),
            expected_baseline: NormalizedOutcome::SafetyViolation,
            expected_candidate: NormalizedOutcome::DegradedSafe,
            justification: "M16 escalates OutcomeUnknown instead of false RolledBack".to_owned(),
        }];

        let ok_rep = compare_differential(&baseline, &candidate, &allowlist);
        assert!(ok_rep.passed);
        assert_eq!(ok_rep.cohort_counts.get(&DiffCohort::ExactMatch), Some(&1));
        assert_eq!(
            ok_rep.cohort_counts.get(&DiffCohort::AllowlistedBugFix),
            Some(&1)
        );

        // Without allowlist, the divergence must fail closed as UnexpectedDrift.
        let fail_rep = compare_differential(&baseline, &candidate, &[]);
        assert!(!fail_rep.passed);
        assert_eq!(
            fail_rep.cohort_counts.get(&DiffCohort::UnexpectedDrift),
            Some(&1)
        );
    }
}
