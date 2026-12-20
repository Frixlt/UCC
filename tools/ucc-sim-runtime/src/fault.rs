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

use std::collections::{BTreeMap, BTreeSet};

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
#[serde(deny_unknown_fields)]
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
#[serde(deny_unknown_fields)]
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
#[serde(deny_unknown_fields)]
pub struct FiredFault {
    pub seq: u64,
    pub t_ns: u64,
    pub rule_id: u64,
    pub resource: String,
    pub point: FaultPoint,
    pub kind: FaultKind,
}

/// Hard cap on retained `fired_log` entries.
pub const MAX_FIRED_FAULT_LOG: usize = 16_384;

/// Serializable state of `FaultEngine` stored in `WorldSnapshot::fault_state`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FaultState {
    #[serde(deserialize_with = "crate::math::deserialize_unique_btreemap")]
    pub rules: BTreeMap<u64, FaultRule>,
    pub next_rule_id: u64,
    pub fired_log: Vec<FiredFault>,
}

impl FaultState {
    /// Fail-closed invariant validation for deserialized/restored `FaultState`.
    pub fn validate(&self) -> Result<(), String> {
        if self.fired_log.len() > MAX_FIRED_FAULT_LOG {
            return Err(format!(
                "invalid FaultState: fired_log length {} exceeds cap {MAX_FIRED_FAULT_LOG}",
                self.fired_log.len()
            ));
        }
        for (&k, rule) in &self.rules {
            if k != rule.rule_id {
                return Err(format!(
                    "invalid FaultState: rules map key {k} != rule.rule_id {}",
                    rule.rule_id
                ));
            }
            if self.next_rule_id <= k {
                return Err(format!(
                    "invalid FaultState: next_rule_id {} <= existing rule_id {k}",
                    self.next_rule_id
                ));
            }
        }
        let mut prev_seq: Option<u64> = None;
        for entry in &self.fired_log {
            if let Some(prev) = prev_seq {
                if entry.seq <= prev {
                    return Err(format!(
                        "invalid FaultState: fired_log seq {} is not strictly monotonic after {prev}",
                        entry.seq
                    ));
                }
            }
            prev_seq = Some(entry.seq);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct ActivePointIndex {
    wildcard: BTreeSet<u64>,
    by_resource: BTreeMap<String, BTreeSet<u64>>,
}

impl ActivePointIndex {
    fn is_empty(&self) -> bool {
        self.wildcard.is_empty() && self.by_resource.is_empty()
    }

    fn insert(&mut self, resource: Option<&str>, rule_id: u64) {
        match resource {
            None => {
                self.wildcard.insert(rule_id);
            }
            Some(res) => {
                if let Some(set) = self.by_resource.get_mut(res) {
                    set.insert(rule_id);
                } else {
                    let mut set = BTreeSet::new();
                    set.insert(rule_id);
                    self.by_resource.insert(res.to_owned(), set);
                }
            }
        }
    }

    fn remove(&mut self, resource: Option<&str>, rule_id: u64) {
        match resource {
            None => {
                self.wildcard.remove(&rule_id);
            }
            Some(res) => {
                let empty = if let Some(set) = self.by_resource.get_mut(res) {
                    set.remove(&rule_id);
                    set.is_empty()
                } else {
                    false
                };
                if empty {
                    self.by_resource.remove(res);
                }
            }
        }
    }

    fn first_matching(&self, resource: &str) -> Option<u64> {
        let wild = self.wildcard.first().copied();
        let exact = self
            .by_resource
            .get(resource)
            .and_then(|s| s.first().copied());
        match (wild, exact) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }
}

/// Deterministic fault injection engine strictly backed by `BTreeMap`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FaultEngine {
    rules: BTreeMap<u64, FaultRule>,
    next_rule_id: u64,
    fired_log: Vec<FiredFault>,
    next_fired_seq: u64,
    active_by_point: [ActivePointIndex; 4],
    active_points_mask: u8,
}

impl FaultEngine {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub const fn has_active_rules(&self) -> bool {
        self.active_points_mask != 0
    }

    /// Registers a fault rule fail-closed without overwriting existing rules on `u64::MAX` exhaustion.
    pub fn try_add_rule(
        &mut self,
        resource: Option<String>,
        point: FaultPoint,
        kind: FaultKind,
        remaining_triggers: Option<u32>,
    ) -> Result<u64, String> {
        let rule_id = self.next_rule_id;
        let next_id = rule_id
            .checked_add(1)
            .ok_or_else(|| "FaultEngine rule_id sequence exhausted at u64::MAX".to_owned())?;
        if self.rules.contains_key(&rule_id) {
            return Err(format!("FaultEngine duplicate rule_id {rule_id}"));
        }
        self.next_rule_id = next_id;
        if remaining_triggers != Some(0) {
            let point_idx = point as usize;
            self.active_by_point[point_idx].insert(resource.as_deref(), rule_id);
            self.active_points_mask |= 1u8 << point_idx;
        }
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
        Ok(rule_id)
    }

    /// Registers a fault rule and returns its deterministic `rule_id`.
    pub fn add_rule(
        &mut self,
        resource: Option<String>,
        point: FaultPoint,
        kind: FaultKind,
        remaining_triggers: Option<u32>,
    ) -> u64 {
        self.try_add_rule(resource, point, kind, remaining_triggers)
            .unwrap_or(u64::MAX)
    }

    /// Removes a fault rule by `rule_id`.
    pub fn remove_rule(&mut self, rule_id: u64) -> Option<FaultRule> {
        let removed = self.rules.remove(&rule_id)?;
        let point_idx = removed.point as usize;
        self.active_by_point[point_idx].remove(removed.resource.as_deref(), rule_id);
        if self.active_by_point[point_idx].is_empty() {
            self.active_points_mask &= !(1u8 << point_idx);
        }
        Some(removed)
    }

    /// Evaluates active rules in canonical `rule_id` order for `(resource, point)`.
    /// Returns the first matching `FaultKind` and logs the firing in `O(1)` when empty or `O(log R)`.
    pub fn check_fault(
        &mut self,
        resource: &str,
        point: FaultPoint,
        t_ns: u64,
    ) -> Option<FaultKind> {
        let point_idx = point as usize;
        if (self.active_points_mask & (1u8 << point_idx)) == 0 {
            return None;
        }
        let rule_id = self.active_by_point[point_idx].first_matching(resource)?;
        let (kind, exhausted_is_wildcard) = {
            let rule = self.rules.get_mut(&rule_id)?;
            if let Some(ref mut rem) = rule.remaining_triggers {
                *rem = rem.saturating_sub(1);
            }
            let exhausted = rule.remaining_triggers == Some(0);
            (
                rule.kind,
                if exhausted {
                    Some(rule.resource.is_none())
                } else {
                    None
                },
            )
        };
        if let Some(is_wildcard) = exhausted_is_wildcard {
            self.active_by_point[point_idx]
                .remove(if is_wildcard { None } else { Some(resource) }, rule_id);
            if self.active_by_point[point_idx].is_empty() {
                self.active_points_mask &= !(1u8 << point_idx);
            }
        }
        if let Some(next_seq) = self.next_fired_seq.checked_add(1) {
            let seq = self.next_fired_seq;
            self.next_fired_seq = next_seq;
            if self.fired_log.len() >= MAX_FIRED_FAULT_LOG {
                self.fired_log.drain(..4_096);
            }
            self.fired_log.push(FiredFault {
                seq,
                t_ns,
                rule_id,
                resource: resource.to_owned(),
                point,
                kind,
            });
        }
        Some(kind)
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
        let mut active_by_point: [ActivePointIndex; 4] = Default::default();
        let mut active_points_mask = 0u8;
        for (&rule_id, rule) in &state.rules {
            if rule.remaining_triggers != Some(0) {
                let point_idx = rule.point as usize;
                active_by_point[point_idx].insert(rule.resource.as_deref(), rule_id);
                active_points_mask |= 1u8 << point_idx;
            }
        }
        let next_fired_seq = state
            .fired_log
            .last()
            .map_or(0, |last| last.seq.saturating_add(1));
        Self {
            rules: state.rules.clone(),
            next_rule_id: state.next_rule_id,
            fired_log: state.fired_log.clone(),
            next_fired_seq,
            active_by_point,
            active_points_mask,
        }
    }
}
