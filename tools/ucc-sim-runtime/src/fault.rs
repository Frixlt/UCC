// SPDX-License-Identifier: GPL-3.0-or-later
//! Deterministic `FaultEngine` for Mode A simulation fault injection (Contract C11).
//!
//! Supports fault injection at 4 causal points:
//! - `BeforeStart`
//! - `AfterStartBeforeEffect`
//! - `AfterEffectBeforeAck`
//! - `AfterAckBeforeDurability`
//!
//! Supports fault kinds:
//! - `Timeout`, `AlreadyInFlight`, `OutcomeUnknown`, `EcThermalOverride`, `Enospc`, `TornTail`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Causal point along an operation's execution frontier where a fault can fire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum FaultPoint {
    BeforeStart,
    AfterStartBeforeEffect,
    AfterEffectBeforeAck,
    AfterAckBeforeDurability,
}

/// Fault classes injectable by `FaultEngine`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum FaultKind {
    Timeout,
    AlreadyInFlight,
    OutcomeUnknown,
    EcThermalOverride { override_value: i64 },
    Enospc,
    TornTail,
}

/// A deterministic fault injection rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FaultRule {
    pub rule_id: u64,
    /// Optional resource label filter (`None` matches any resource).
    pub resource: Option<String>,
    pub point: FaultPoint,
    pub kind: FaultKind,
    /// `Some(n)` fires `n` times then deactivates; `None` fires indefinitely.
    pub remaining_triggers: Option<u32>,
}

/// Audit record of an injected fault.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FiredFault {
    pub seq: u64,
    pub t_ns: u64,
    pub rule_id: u64,
    pub resource: String,
    pub point: FaultPoint,
    pub kind: FaultKind,
}

/// Serializable state of `FaultEngine` stored in `WorldSnapshot::fault_state`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FaultState {
    pub rules: BTreeMap<u64, FaultRule>,
    pub next_rule_id: u64,
    pub fired_log: Vec<FiredFault>,
}

/// Deterministic fault injection engine strictly backed by `BTreeMap`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FaultEngine {
    rules: BTreeMap<u64, FaultRule>,
    next_rule_id: u64,
    fired_log: Vec<FiredFault>,
}

impl FaultEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a fault rule and returns its deterministic `rule_id`.
    pub fn add_rule(
        &mut self,
        resource: Option<String>,
        point: FaultPoint,
        kind: FaultKind,
        remaining_triggers: Option<u32>,
    ) -> u64 {
        let rule_id = self.next_rule_id;
        self.next_rule_id = self.next_rule_id.saturating_add(1);
        self.rules.insert(
            rule_id,
            FaultRule {
                rule_id,
                resource,
                point,
                kind,
                remaining_triggers,
            },
        );
        rule_id
    }

    /// Removes a fault rule by `rule_id`.
    pub fn remove_rule(&mut self, rule_id: u64) -> Option<FaultRule> {
        self.rules.remove(&rule_id)
    }

    /// Evaluates rules in canonical `rule_id` order for `(resource, point)`.
    /// Returns the first matching `FaultKind` and logs the firing in a single `BTreeMap` pass.
    pub fn check_fault(
        &mut self,
        resource: &str,
        point: FaultPoint,
        t_ns: u64,
    ) -> Option<FaultKind> {
        for (&rule_id, rule) in &mut self.rules {
            if rule.point != point {
                continue;
            }
            if let Some(ref target_res) = rule.resource {
                if target_res != resource {
                    continue;
                }
            }
            if rule.remaining_triggers == Some(0) {
                continue;
            }

            if let Some(ref mut rem) = rule.remaining_triggers {
                *rem = rem.saturating_sub(1);
            }
            let kind = rule.kind;
            let seq = self.fired_log.len() as u64;
            self.fired_log.push(FiredFault {
                seq,
                t_ns,
                rule_id,
                resource: resource.to_owned(),
                point,
                kind,
            });
            return Some(kind);
        }
        None
    }

    pub fn fired_log(&self) -> &[FiredFault] {
        &self.fired_log
    }

    pub fn snapshot_state(&self) -> FaultState {
        FaultState {
            rules: self.rules.clone(),
            next_rule_id: self.next_rule_id,
            fired_log: self.fired_log.clone(),
        }
    }

    pub fn from_state(state: &FaultState) -> Self {
        Self {
            rules: state.rules.clone(),
            next_rule_id: state.next_rule_id,
            fired_log: state.fired_log.clone(),
        }
    }
}
