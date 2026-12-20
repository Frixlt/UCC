// SPDX-License-Identifier: GPL-3.0-or-later
//! Document, D-Bus interface, DoD arithmetic, and WriteState parsers for `xtask arch-docs`.

use std::collections::BTreeSet;

pub const PLAN_REL: &str = "docs/architecture/UCC_V1_1_TO_V2_0_MASTER_PLAN.md";
pub const M16_REL: &str = "docs/architecture/M16_ARCHITECTURE_PLAN_V1_1.md";
pub const MIGRATION_REL: &str = "docs/rust/MIGRATION_PLAN.md";
pub const AGENTS_REL: &str = "AGENTS.md";
pub const TRACEABILITY_REL: &str = "docs/architecture/REQUIREMENTS_TRACEABILITY.toml";
pub const CONTRACTS_REL: &str = "docs/architecture/ARCHITECTURE_CONTRACTS.md";
pub const ROADMAP_REL: &str = "docs/architecture/FINAL_ROADMAP.md";
pub const AUDIT_REGISTRY_REL: &str = "docs/architecture/CONSISTENCY_AUDIT_REGISTRY.md";
pub const OLD_PLAN_NAME: &str = "UCC_V1_1_TO_V2_0_MASTER_PLAN_V4_1.md";

pub const MANDATORY_FILES: &[&str] = &[
    PLAN_REL,
    M16_REL,
    MIGRATION_REL,
    AGENTS_REL,
    TRACEABILITY_REL,
    CONTRACTS_REL,
    ROADMAP_REL,
    AUDIT_REGISTRY_REL,
    "docs/architecture/TARGET_ARCHITECTURE.md",
    "docs/architecture/FEASIBILITY_AND_PROOF_MATRIX.md",
    "docs/architecture/TECHNOLOGY_DECISIONS.md",
];

pub const FORBIDDEN_CONTRADICTION_PHRASES: &[&str] = &[
    "Матрица усечения `Phase 0b No-Go",
    "Удаляется из §5.1",
    "остаются полностью нетронутыми ровно",
    "UWCC_HB_CLAIM",
    "floor(T)",
    "Уровень B (базовый, работает на всех бэкендах)",
    "автоматическим fallback на сериализованный read-before-compensate",
];

pub const DECLARED_AUX_STATES: &[&str] = &[
    "Suspended",
    "Resuming",
    "Running",
    "Fenced",
    "Claimed",
    "Healthy",
    "Stopped",
    "Poisoned",
    "Degraded",
    "Committed",
    "RestorePending",
    "VerifiedAuto",
    "UnknownLocked",
    "Started",
    "Retired",
    "Intent",
    "Queued",
    "QuiescentApplied",
    "QuiescentNotApplied",
    "Unresolved",
    "NotApplied",
    "AppliedDurable",
    "AppliedDurabilityUnknown",
    "CancelledBeforeStart",
    "InFlight",
    "RolledBack",
    "PartiallyApplied",
    "Unknown",
    "Active",
    "Tripped",
    "AutoVerified",
    "ManualArmed",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DbusApiStats {
    pub methods: usize,
    pub signals: usize,
}

fn find_duplicates(tokens: &[String]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut dups = BTreeSet::new();
    for t in tokens {
        if !seen.insert(t.as_str()) {
            dups.insert(t.clone());
        }
    }
    dups.into_iter().collect()
}

pub fn parse_contract_ids(text: &str) -> (BTreeSet<String>, Vec<String>) {
    let mut tokens = Vec::new();
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("## ") else {
            continue;
        };
        let rest = rest.trim_start();
        let bytes = rest.as_bytes();
        if bytes.len() >= 3
            && bytes[0] == b'C'
            && bytes[1].is_ascii_digit()
            && bytes[2].is_ascii_digit()
            && bytes.get(3).is_none_or(|b| !b.is_ascii_alphanumeric())
        {
            tokens.push(rest[..3].to_string());
        }
    }
    let dups = find_duplicates(&tokens);
    (tokens.into_iter().collect(), dups)
}

pub fn parse_roadmap_gates(text: &str) -> (BTreeSet<String>, Vec<String>) {
    let mut tokens = Vec::new();
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("## ") else {
            continue;
        };
        let tok = rest.trim();
        if tok.starts_with("G-")
            && tok.len() > 2
            && tok
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-')
        {
            tokens.push(tok.to_string());
        }
    }
    let dups = find_duplicates(&tokens);
    (tokens.into_iter().collect(), dups)
}

pub fn parse_writestate_variants(plan_text: &str) -> Result<BTreeSet<String>, String> {
    let start = plan_text
        .find("pub enum WriteState")
        .ok_or_else(|| "Could not locate `pub enum WriteState` in Master Plan.".to_string())?;
    let after = &plan_text[start..];
    let open = after
        .find('{')
        .ok_or_else(|| "Malformed `pub enum WriteState` block.".to_string())?;
    let body_start = &after[open + 1..];
    let close = body_start
        .find("\n}")
        .or_else(|| body_start.find("\n    }"))
        .or_else(|| body_start.find('}'))
        .ok_or_else(|| "Unterminated `pub enum WriteState` block.".to_string())?;
    let mut variants = BTreeSet::new();
    for raw in body_start[..close].lines() {
        let cleaned = raw.split("//").next().unwrap_or("").trim();
        let ident = cleaned.strip_suffix(',').unwrap_or(cleaned).trim();
        if is_pascal_ident(ident) {
            variants.insert(ident.to_string());
        }
    }
    Ok(variants)
}

fn is_pascal_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_uppercase() && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn strip_parens(mut s: String) -> String {
    loop {
        let Some(open) = s.rfind('(') else {
            return s;
        };
        let Some(rel_close) = s[open..].find(')') else {
            return s;
        };
        s.replace_range(open..=open + rel_close, " ");
    }
}

pub fn check_transition_closure(
    plan_text: &str,
    declared_writestate: &BTreeSet<String>,
) -> Vec<String> {
    let mut allowed: BTreeSet<&str> = declared_writestate.iter().map(String::as_str).collect();
    for s in DECLARED_AUX_STATES {
        allowed.insert(*s);
    }
    let mut errors = Vec::new();
    for (idx, raw) in plan_text.lines().enumerate() {
        let line = raw.trim();
        if !line.contains('→') && !line.contains("->") {
            continue;
        }
        let no_paren = strip_parens(line.to_string());
        let cleaned = no_paren.replace(['`', '*'], "");
        let is_explicit = cleaned.contains("Transition:");
        let mentions_ws = declared_writestate
            .iter()
            .any(|v| contains_word(line, v.as_str()));
        if !is_explicit && !mentions_ws {
            continue;
        }
        let mut seen_bad = BTreeSet::new();
        for seg in cleaned.split(['→']).flat_map(|p| p.split("->")) {
            let trimmed = seg.trim();
            if trimmed.starts_with('{') {
                if let Some(end) = trimmed.find('}') {
                    validate_state_tokens(
                        &trimmed[1..end],
                        ',',
                        &allowed,
                        &mut seen_bad,
                        idx + 1,
                        line,
                        &mut errors,
                    );
                }
            } else {
                let first_chunk = trimmed
                    .split_whitespace()
                    .take_while(|w| {
                        let w = w.trim_matches(|c: char| {
                            !c.is_ascii_alphanumeric() && c != '_' && c != '|'
                        });
                        w == "|" || is_pascal_ident(w)
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                if !first_chunk.is_empty() {
                    validate_state_tokens(
                        &first_chunk,
                        '|',
                        &allowed,
                        &mut seen_bad,
                        idx + 1,
                        line,
                        &mut errors,
                    );
                }
            }
        }
    }
    errors
}

fn validate_state_tokens(
    raw: &str,
    sep: char,
    allowed: &BTreeSet<&str>,
    seen_bad: &mut BTreeSet<String>,
    lineno: usize,
    line: &str,
    errors: &mut Vec<String>,
) {
    for tok in raw.split(sep) {
        let state = tok
            .trim()
            .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_');
        if is_pascal_ident(state) && !allowed.contains(state) && seen_bad.insert(state.to_string())
        {
            errors.push(format!(
                "Undeclared state `{state}` referenced in transition at line {lineno}: {line}"
            ));
        }
    }
}

pub fn check_dod_arithmetic(plan_text: &str) -> Vec<String> {
    let mut errors = Vec::new();
    let s51_count = plan_text
        .lines()
        .filter(|l| l.starts_with("### 5.1."))
        .count();
    if s51_count > 1 {
        errors.push(format!(
            "Duplicate §5.1 heading detected in Master Plan (found {s51_count}, expected 1)."
        ));
    }
    let s511_count = plan_text
        .lines()
        .filter(|l| l.starts_with("#### 5.1.1."))
        .count();
    if s511_count > 1 {
        errors.push(format!(
            "Duplicate §5.1.1 heading detected in Master Plan (found {s511_count}, expected 1)."
        ));
    }
    let declared_total = plan_text
        .lines()
        .find(|l| l.starts_with("### 5.1."))
        .and_then(extract_dod_heading_total);
    if declared_total.is_none() {
        errors.push("Missing §5.1 DoD total count in heading.".to_string());
    }
    check_dod_body(plan_text, declared_total, &mut errors);
    for phrase in FORBIDDEN_CONTRADICTION_PHRASES {
        if plan_text.contains(phrase) {
            errors.push(format!(
                "Forbidden contradictory phrase detected in Master Plan (`{phrase}`)."
            ));
        }
    }
    if !has_blocked_in_s511(plan_text) {
        errors.push("Master Plan missing mandatory `BLOCKED` gate policy (A01-01).".to_string());
    }
    errors
}

fn extract_dod_heading_total(line: &str) -> Option<usize> {
    let suffix = " пунктов";
    let idx = line.find(suffix)?;
    let before = &line[..idx];
    let open = before.rfind('(')?;
    before[open + 1..].trim().parse().ok()
}

fn check_dod_body(plan_text: &str, declared_total: Option<usize>, errors: &mut Vec<String>) {
    let Some(s51_pos) = plan_text.find("### 5.1.") else {
        errors.push("Missing §5.1 body before §5.1.1.".to_string());
        return;
    };
    let rest = &plan_text[s51_pos..];
    let Some(s511_rel) = rest.find("\n#### 5.1.1.") else {
        errors.push("Missing §5.1 body before §5.1.1.".to_string());
        return;
    };
    let body = &rest[..s511_rel];
    let mut group_counts = Vec::new();
    for line in body.lines() {
        let Some(after_num) = line.split_once(". **") else {
            continue;
        };
        if !after_num.0.chars().all(|c| c.is_ascii_digit()) || after_num.0.is_empty() {
            continue;
        }
        if let Some(end_bold) = after_num.1.find("):**") {
            let inside = &after_num.1[..end_bold];
            if let Some(open) = inside.rfind('(') {
                if let Ok(n) = inside[open + 1..].trim().parse::<usize>() {
                    group_counts.push(n);
                }
            }
        }
    }
    if group_counts.is_empty() {
        errors.push("No numbered DoD groups found in §5.1.".to_string());
    } else if let Some(total) = declared_total {
        let sum: usize = group_counts.iter().sum();
        if sum != total {
            errors.push(format!(
                "§5.1 DoD sum mismatch: declared {total}, sum of groups {group_counts:?} = {sum}."
            ));
        }
    }
}

fn has_blocked_in_s511(plan_text: &str) -> bool {
    let Some(start) = plan_text.find("#### 5.1.1.") else {
        return false;
    };
    let tail = &plan_text[start..];
    let end = tail[11..]
        .find("\n##")
        .map_or(tail.len(), |offset| offset + 11);
    contains_word(&tail[..end], "BLOCKED")
}

pub fn parse_dbus_interface(text: &str) -> Result<DbusApiStats, String> {
    let prod_text = text.split("#[cfg(test)]").next().unwrap_or(text);
    let mut signals = 0usize;
    let mut method_names = Vec::new();
    let mut pending_signal = false;
    let mut pending_property = false;
    let mut pending_names = Vec::new();

    for raw in prod_text.lines() {
        let line = raw.split("//").next().unwrap_or("").trim();
        if let Some(body) = extract_zbus_attr(line) {
            if contains_word(body, "property") {
                pending_property = true;
            }
            if contains_word(body, "signal") {
                pending_signal = true;
            }
            if let Some(name) = extract_zbus_name(body) {
                pending_names.push(name);
            }
            continue;
        }
        if line.is_empty() || line.starts_with("#[") {
            continue;
        }
        if !pending_property {
            if pending_signal {
                signals += 1;
            } else {
                method_names.append(&mut pending_names);
            }
        }
        pending_signal = false;
        pending_property = false;
        pending_names.clear();
    }

    let unique: BTreeSet<&str> = method_names.iter().map(String::as_str).collect();
    if method_names.len() != unique.len() {
        return Err(format!(
            "Duplicate D-Bus method names detected ({} total vs {} unique).",
            method_names.len(),
            unique.len()
        ));
    }
    if method_names.is_empty() || signals == 0 {
        return Err(format!(
            "Unexpected D-Bus API counts (methods={}, signals={signals}).",
            method_names.len()
        ));
    }
    Ok(DbusApiStats {
        methods: method_names.len(),
        signals,
    })
}

fn extract_zbus_attr(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("#[zbus(")?;
    let close = rest.rfind(")]")?;
    Some(&rest[..close])
}

fn extract_zbus_name(body: &str) -> Option<String> {
    let idx = body.find("name")?;
    let after = body[idx + 4..].trim_start();
    let after_eq = after.strip_prefix('=')?.trim_start();
    let after_q = after_eq.strip_prefix('"')?;
    let end_q = after_q.find('"')?;
    Some(after_q[..end_q].to_string())
}

pub fn contains_word(haystack: &str, word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(word) {
        let pos = start + rel;
        let end = pos + word.len();
        let left_ok = pos == 0 || !is_word_byte(bytes[pos - 1]);
        let right_ok = end == bytes.len() || !is_word_byte(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        start = pos + 1;
    }
    false
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

pub fn contains_not_preceded_by_digit(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(needle) {
        let pos = start + rel;
        if pos == 0 || !bytes[pos - 1].is_ascii_digit() {
            return true;
        }
        start = pos + 1;
    }
    false
}
