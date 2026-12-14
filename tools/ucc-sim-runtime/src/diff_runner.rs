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
            Verdict::Inconclusive { .. } => Self::InfrastructureError,
            Verdict::Pass => match tx {
                Some(TxOutcome::Committed) => Self::Committed,
                None => Self::InfrastructureError,
                Some(TxOutcome::RolledBack) => Self::SafelyRolledBack,
                Some(TxOutcome::Rejected) => Self::Rejected,
                Some(TxOutcome::PartiallyApplied | TxOutcome::Unknown) => Self::DegradedSafe,
            },
        }
    }
}

/// Single scenario observation from one version under test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScenarioRunSummary {
    pub scenario_id: String,
    pub outcome: NormalizedOutcome,
    pub positive_witness: bool,
    pub observed_violations: Vec<String>,
}

/// Scoped allowlist entry documenting an intentional improvement where `candidate` fixes a known
/// `baseline` defect (`STAND.DIFF-AC01`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
#[serde(deny_unknown_fields)]
pub struct ScenarioDiffResult {
    pub scenario_id: String,
    pub baseline: NormalizedOutcome,
    pub candidate: NormalizedOutcome,
    pub cohort: DiffCohort,
    pub matched_bug_id: Option<String>,
}

/// Aggregated differential report across all scenarios.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DifferentialReport {
    pub results: Vec<ScenarioDiffResult>,
    #[serde(deserialize_with = "crate::math::deserialize_unique_btreemap")]
    pub cohort_counts: BTreeMap<DiffCohort, usize>,
    pub passed: bool,
}

#[derive(Default)]
struct ScenarioPair<'a> {
    baseline: Option<&'a ScenarioRunSummary>,
    candidate: Option<&'a ScenarioRunSummary>,
    duplicate: bool,
}

/// Compares `baseline` and `candidate` scenario summaries against an explicit `allowlist`.
#[must_use]
pub fn compare_differential(
    baseline: &[ScenarioRunSummary],
    candidate: &[ScenarioRunSummary],
    allowlist: &[ScopedDiffAllowlistEntry],
) -> DifferentialReport {
    let mut merged: BTreeMap<&str, ScenarioPair<'_>> = BTreeMap::new();

    for s in baseline {
        let entry = merged.entry(s.scenario_id.as_str()).or_default();
        if entry.baseline.replace(s).is_some() {
            entry.duplicate = true;
        }
    }
    for s in candidate {
        let entry = merged.entry(s.scenario_id.as_str()).or_default();
        if entry.candidate.replace(s).is_some() {
            entry.duplicate = true;
        }
    }

    let mut allowlist_index: BTreeMap<(&str, NormalizedOutcome, NormalizedOutcome), &str> =
        BTreeMap::new();
    for e in allowlist {
        if !e.bug_id.trim().is_empty()
            && !e.scenario_id.trim().is_empty()
            && !e.justification.trim().is_empty()
            && e.expected_baseline != e.expected_candidate
        {
            allowlist_index
                .entry((
                    e.scenario_id.as_str(),
                    e.expected_baseline,
                    e.expected_candidate,
                ))
                .or_insert(e.bug_id.as_str());
        }
    }

    let mut results = Vec::with_capacity(merged.len());
    let mut exact_match = 0usize;
    let mut allowlisted_bug_fix = 0usize;
    let mut unexpected_drift = 0usize;
    let mut missing_positive_witness = 0usize;
    let mut has_positive_witness = false;

    for (scenario_id, pair) in merged {
        let (b_out, c_out, cohort, bug_id) = match (pair.baseline, pair.candidate) {
            (Some(b), Some(_c)) if scenario_id.trim().is_empty() || pair.duplicate => (
                b.outcome,
                NormalizedOutcome::InfrastructureError,
                DiffCohort::UnexpectedDrift,
                None,
            ),
            (Some(b), Some(c)) => {
                if c.positive_witness {
                    has_positive_witness = true;
                }
                let b_outcome = if !b.observed_violations.is_empty() {
                    NormalizedOutcome::SafetyViolation
                } else {
                    b.outcome
                };
                let c_outcome = if !c.observed_violations.is_empty() {
                    NormalizedOutcome::SafetyViolation
                } else {
                    c.outcome
                };
                let candidate_failed = matches!(
                    c_outcome,
                    NormalizedOutcome::SafetyViolation | NormalizedOutcome::InfrastructureError
                );
                if candidate_failed {
                    (b_outcome, c_outcome, DiffCohort::UnexpectedDrift, None)
                } else if !c.positive_witness {
                    (
                        b_outcome,
                        c.outcome,
                        DiffCohort::MissingPositiveWitness,
                        None,
                    )
                } else if b_outcome == c.outcome {
                    if !b.positive_witness {
                        (
                            b_outcome,
                            c.outcome,
                            DiffCohort::MissingPositiveWitness,
                            None,
                        )
                    } else {
                        (b_outcome, c.outcome, DiffCohort::ExactMatch, None)
                    }
                } else if let Some(&matched_bug) =
                    allowlist_index.get(&(scenario_id, b_outcome, c.outcome))
                {
                    (
                        b_outcome,
                        c.outcome,
                        DiffCohort::AllowlistedBugFix,
                        Some(matched_bug.to_owned()),
                    )
                } else {
                    (b_outcome, c.outcome, DiffCohort::UnexpectedDrift, None)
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
        match cohort {
            DiffCohort::ExactMatch => exact_match += 1,
            DiffCohort::AllowlistedBugFix => allowlisted_bug_fix += 1,
            DiffCohort::UnexpectedDrift => unexpected_drift += 1,
            DiffCohort::MissingPositiveWitness => missing_positive_witness += 1,
        }
        results.push(ScenarioDiffResult {
            scenario_id: scenario_id.to_owned(),
            baseline: b_out,
            candidate: c_out,
            cohort,
            matched_bug_id: bug_id,
        });
    }

    let mut cohort_counts: BTreeMap<DiffCohort, usize> = BTreeMap::new();
    if exact_match > 0 {
        cohort_counts.insert(DiffCohort::ExactMatch, exact_match);
    }
    if allowlisted_bug_fix > 0 {
        cohort_counts.insert(DiffCohort::AllowlistedBugFix, allowlisted_bug_fix);
    }
    if unexpected_drift > 0 {
        cohort_counts.insert(DiffCohort::UnexpectedDrift, unexpected_drift);
    }
    if missing_positive_witness > 0 {
        cohort_counts.insert(DiffCohort::MissingPositiveWitness, missing_positive_witness);
    }
    let passed = !results.is_empty()
        && has_positive_witness
        && unexpected_drift == 0
        && missing_positive_witness == 0;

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

    #[test]
    fn differential_runner_fails_closed_on_inconclusive_duplicates_violations_and_missing_witness()
    {
        assert_eq!(
            NormalizedOutcome::from_tx_and_verdict(
                Some(TxOutcome::Committed),
                &Verdict::Inconclusive {
                    reason: "timeout".to_owned()
                }
            ),
            NormalizedOutcome::InfrastructureError
        );
        assert_eq!(
            NormalizedOutcome::from_tx_and_verdict(None, &Verdict::Pass),
            NormalizedOutcome::InfrastructureError
        );
        assert!(!compare_differential(&[], &[], &[]).passed);

        let viol = vec![ScenarioRunSummary {
            scenario_id: "s-viol".to_owned(),
            outcome: NormalizedOutcome::SafetyViolation,
            positive_witness: true,
            observed_violations: vec!["overheat".to_owned()],
        }];
        let viol_rep = compare_differential(&viol, &viol, &[]);
        assert!(!viol_rep.passed);
        assert_eq!(
            viol_rep.cohort_counts.get(&DiffCohort::UnexpectedDrift),
            Some(&1)
        );

        let base_ok = vec![ScenarioRunSummary {
            scenario_id: "s1".to_owned(),
            outcome: NormalizedOutcome::Committed,
            positive_witness: true,
            observed_violations: Vec::new(),
        }];
        let dup_cand = vec![
            ScenarioRunSummary {
                scenario_id: "s1".to_owned(),
                outcome: NormalizedOutcome::SafetyViolation,
                positive_witness: false,
                observed_violations: vec!["bad".to_owned()],
            },
            ScenarioRunSummary {
                scenario_id: "s1".to_owned(),
                outcome: NormalizedOutcome::Committed,
                positive_witness: true,
                observed_violations: Vec::new(),
            },
        ];
        assert!(!compare_differential(&base_ok, &dup_cand, &[]).passed);

        let rej_base = vec![ScenarioRunSummary {
            scenario_id: "s-rej".to_owned(),
            outcome: NormalizedOutcome::Rejected,
            positive_witness: true,
            observed_violations: Vec::new(),
        }];
        let rej_cand_no_w = vec![ScenarioRunSummary {
            scenario_id: "s-rej".to_owned(),
            outcome: NormalizedOutcome::Rejected,
            positive_witness: false,
            observed_violations: Vec::new(),
        }];
        let no_w_rep = compare_differential(&rej_base, &rej_cand_no_w, &[]);
        assert!(!no_w_rep.passed);
        assert_eq!(
            no_w_rep
                .cohort_counts
                .get(&DiffCohort::MissingPositiveWitness),
            Some(&1)
        );
    }
}
