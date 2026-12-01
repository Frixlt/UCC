#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Automated consistency checker (K-1) for architecture docs vs live codebase."""

from __future__ import annotations

import argparse
from pathlib import Path
import re
import sys
import tomllib

SCRIPT_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPT_DIR))

import badge_stats  # noqa: E402

PLAN_REL = "docs/architecture/UCC_V1_1_TO_V2_0_MASTER_PLAN.md"
M16_REL = "docs/architecture/M16_ARCHITECTURE_PLAN_V1_1.md"
MIGRATION_REL = "docs/rust/MIGRATION_PLAN.md"
AGENTS_REL = "AGENTS.md"
TRACEABILITY_REL = "docs/architecture/REQUIREMENTS_TRACEABILITY.toml"
OLD_PLAN_NAME = "UCC_V1_1_TO_V2_0_MASTER_PLAN_V4_1.md"

MANDATORY_FILES = (
    PLAN_REL,
    M16_REL,
    MIGRATION_REL,
    AGENTS_REL,
    TRACEABILITY_REL,
    "docs/architecture/TARGET_ARCHITECTURE.md",
    "docs/architecture/ARCHITECTURE_CONTRACTS.md",
    "docs/architecture/FINAL_ROADMAP.md",
    "docs/architecture/FEASIBILITY_AND_PROOF_MATRIX.md",
    "docs/architecture/TECHNOLOGY_DECISIONS.md",
)

# Declared lifecycle / ownership / hardware-health / persistence states used in
# non-WriteState transitions across the Master Plan.
DECLARED_AUX_STATES = {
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
}

FORBIDDEN_PRUNING_PHRASES = (
    "Матрица усечения `Phase 0b No-Go",
    "Удаляется из §5.1",
    "остаются полностью нетронутыми ровно",
)


def parse_writestate_variants(plan_text: str) -> set[str]:
    match = re.search(
        r"pub enum WriteState\s*\{(.*?)\n\}",
        plan_text,
        flags=re.DOTALL,
    )
    if not match:
        raise ValueError("Could not locate `pub enum WriteState` in Master Plan.")
    variants: set[str] = set()
    for line in match.group(1).splitlines():
        cleaned = line.split("//", 1)[0].strip()
        if not cleaned:
            continue
        m = re.match(r"^([A-Z][A-Za-z0-9_]*)\s*,?$", cleaned)
        if m:
            variants.add(m.group(1))
    return variants


def check_transition_closure(plan_text: str, declared_writestate: set[str]) -> list[str]:
    """Verify that explicit state transition lines never reference undeclared states."""
    errors: list[str] = []
    allowed_states = declared_writestate | DECLARED_AUX_STATES

    for lineno, raw_line in enumerate(plan_text.splitlines(), start=1):
        line = raw_line.strip()
        if "→" not in line and "->" not in line:
            continue

        is_explicit_transition = bool(re.search(r"\bTransition\s*:", line))
        # Also inspect bullet lines inside the WriteState transition list
        is_writestate_line = any(
            re.search(rf"\b{re.escape(v)}\b", line) for v in declared_writestate
        ) and bool(re.search(r"(?:→|->)\s*`?[A-Z][A-Za-z0-9_]*", line))

        if not (is_explicit_transition or is_writestate_line):
            continue

        # Strip markdown backticks and parenthetical prose comments before scanning edges
        cleaned = re.sub(r"\([^)]*\)", " ", line)
        cleaned = cleaned.replace("`", "")

        for m in re.finditer(
            r"([A-Z][A-Za-z0-9_]*)\s*(?:→|->)\s*([A-Z][A-Za-z0-9_]*(?:\s*\|\s*[A-Z][A-Za-z0-9_]*)*)",
            cleaned,
        ):
            src = m.group(1)
            dsts = [tok.strip() for tok in m.group(2).split("|") if tok.strip()]
            for state in [src, *dsts]:
                if state not in allowed_states:
                    errors.append(
                        f"Undeclared state `{state}` referenced in transition at line {lineno}: {line}"
                    )

        # Also catch `{A, B} → C | D` patterns
        for m in re.finditer(
            r"\{([A-Za-z0-9_,\s]+)\}\s*(?:→|->)\s*([A-Z][A-Za-z0-9_]*(?:\s*\|\s*[A-Z][A-Za-z0-9_]*)*)",
            cleaned,
        ):
            srcs = [tok.strip() for tok in m.group(1).split(",") if tok.strip()]
            dsts = [tok.strip() for tok in m.group(2).split("|") if tok.strip()]
            for state in [*srcs, *dsts]:
                if state not in allowed_states:
                    errors.append(
                        f"Undeclared state `{state}` referenced in set-transition at line {lineno}: {line}"
                    )

    return errors


def check_dod_arithmetic(plan_text: str) -> list[str]:
    errors: list[str] = []
    heading = re.search(r"### 5\.1\..*?\((\d+) пунктов", plan_text)
    if not heading:
        return ["Missing §5.1 DoD total count in heading."]
    declared_total = int(heading.group(1))

    s51_match = re.search(
        r"### 5\.1\..*?\n(.*?)\n#### 5\.1\.1\.",
        plan_text,
        flags=re.DOTALL,
    )
    if not s51_match:
        return ["Missing §5.1 body before §5.1.1."]
    s51_body = s51_match.group(1)

    group_counts = [
        int(m.group(1))
        for m in re.finditer(r"^\d+\.\s+\*\*[^*]+\((\d+)\):\*\*", s51_body, flags=re.MULTILINE)
    ]
    if not group_counts:
        errors.append("No numbered DoD groups found in §5.1.")
    elif sum(group_counts) != declared_total:
        errors.append(
            f"§5.1 DoD sum mismatch: declared {declared_total}, sum of groups {group_counts} = {sum(group_counts)}."
        )

    for phrase in FORBIDDEN_PRUNING_PHRASES:
        if phrase in plan_text:
            errors.append(
                f"Forbidden No-Go scope-pruning loophole detected in Master Plan (`{phrase}`); use BLOCKED gate policy (A01-01)."
            )

    if "BLOCKED" not in plan_text:
        errors.append("Master Plan missing mandatory `BLOCKED` gate policy (A01-01).")

    return errors


def check_traceability_toml(toml_path: Path) -> list[str]:
    errors: list[str] = []
    try:
        data = tomllib.loads(toml_path.read_text(encoding="utf-8"))
    except Exception as exc:  # noqa: BLE001
        return [f"Failed to parse {TRACEABILITY_REL}: {exc}"]

    reqs = data.get("requirement")
    if not isinstance(reqs, list) or len(reqs) < 70:
        return [f"{TRACEABILITY_REL}: expected >= 70 requirement entries, found {len(reqs) if isinstance(reqs, list) else 'invalid'}."]

    seen_ids: set[str] = set()
    for idx, req in enumerate(reqs, start=1):
        if not isinstance(req, dict):
            errors.append(f"{TRACEABILITY_REL}: requirement #{idx} is not a table.")
            continue
        req_id = req.get("id")
        if not req_id or not isinstance(req_id, str):
            errors.append(f"{TRACEABILITY_REL}: requirement #{idx} missing string `id`.")
        elif req_id in seen_ids:
            errors.append(f"{TRACEABILITY_REL}: duplicate requirement id `{req_id}`.")
        else:
            seen_ids.add(req_id)

        for field in ("release", "gate", "invariants", "acceptance_tests"):
            if not req.get(field):
                errors.append(f"{TRACEABILITY_REL}: requirement `{req_id or idx}` missing `{field}`.")

    return errors


def check_repo_consistency(repo_root: Path) -> list[str]:
    errors: list[str] = []

    # 0. Mandatory architecture & migration files MUST exist (closes K-1 false-green #1)
    missing_files = [rel for rel in MANDATORY_FILES if not (repo_root / rel).is_file()]
    if missing_files:
        for rel in missing_files:
            errors.append(f"Missing mandatory architecture/migration document: {rel}")
        return errors

    plan_path = repo_root / PLAN_REL
    plan_text = plan_path.read_text(encoding="utf-8")
    errors.extend(check_dod_arithmetic(plan_text))

    # 1. Check WriteState completeness & transition closure (closes K-1 false-green #2)
    try:
        variants = parse_writestate_variants(plan_text)
    except ValueError as exc:
        errors.append(str(exc))
        variants = set()

    required_variants = {
        "NotStarted",
        "Dispatched",
        "ConfirmedApplied",
        "ConfirmedNotApplied",
        "OutcomeUnknown",
        "Superseded",
        "CompensationPending",
        "Compensated",
        "CompensationUnknown",
        "CompensationFailed",
        "CompensationConflict",
    }
    missing_variants = sorted(required_variants - variants)
    if missing_variants:
        errors.append(f"WriteState missing required variants: {', '.join(missing_variants)}")

    if variants:
        errors.extend(check_transition_closure(plan_text, variants))

    # 2. Validate REQUIREMENTS_TRACEABILITY.toml
    errors.extend(check_traceability_toml(repo_root / TRACEABILITY_REL))

    # 3. Check live D-Bus method/signal parity across Master Plan, M16 plan, and Migration Plan
    dbus = badge_stats.parse_dbus_interface(
        (repo_root / "crates/ucc-dbus/src/interface.rs").read_text(encoding="utf-8")
    )
    expected_dbus = f"{dbus.methods} D-Bus методов + {dbus.signals} сигналов"
    if expected_dbus not in plan_text:
        errors.append(f"Master Plan missing exact live D-Bus count `{expected_dbus}`.")

    m16_text = (repo_root / M16_REL).read_text(encoding="utf-8")
    if f"{dbus.methods} D-Bus/IPC методов и {dbus.signals} сигналов" not in m16_text:
        errors.append(f"{M16_REL} out of sync with live D-Bus count ({dbus.methods}/{dbus.signals}).")

    migration_text = (repo_root / MIGRATION_REL).read_text(encoding="utf-8")
    if expected_dbus not in migration_text:
        errors.append(f"{MIGRATION_REL} missing exact live D-Bus count `{expected_dbus}`.")

    # 4. Check 8 manifests parity in AGENTS.md, Master Plan & Migration Plan
    agents_text = (repo_root / AGENTS_REL).read_text(encoding="utf-8")
    if "syncs all 6 manifests" in agents_text:
        errors.append("AGENTS.md still claims `syncs all 6 manifests` (actual: 8 manifests).")
    if "syncs all 8 manifests" not in agents_text:
        errors.append("AGENTS.md missing `syncs all 8 manifests`.")
    if "8 версионируемых манифестов" not in plan_text and "8 манифестов" not in plan_text:
        errors.append("Master Plan missing `8 манифестов` reference.")
    if "8 версионируемых манифестов" not in migration_text and "8 манифестов" not in migration_text:
        errors.append(f"{MIGRATION_REL} missing `8 манифестов` reference.")

    # 5. Check zero stale references to old versioned filename
    if (repo_root / "docs/architecture" / OLD_PLAN_NAME).exists():
        errors.append(f"Old versioned plan file still exists: docs/architecture/{OLD_PLAN_NAME}")

    scan_paths = [
        repo_root / "README.md",
        repo_root / "README.ru.md",
        repo_root / "AGENTS.md",
        repo_root / "docs/ARCHITECTURE.md",
        repo_root / "docs/AI_AGENT_GUIDE.md",
        repo_root / MIGRATION_REL,
    ]
    for path in scan_paths:
        if path.is_file() and OLD_PLAN_NAME in path.read_text(encoding="utf-8"):
            errors.append(f"Stale reference to `{OLD_PLAN_NAME}` in {path.relative_to(repo_root)}")

    return errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Verify architecture docs consistency (K-1).")
    parser.add_argument("--repo-root", default=".")
    args = parser.parse_args(argv)
    errors = check_repo_consistency(Path(args.repo_root).resolve())
    if errors:
        for err in errors:
            print(f"error: {err}", file=sys.stderr)
        return 1
    print("Architecture docs consistency check (K-1): OK")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
