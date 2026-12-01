#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Automated consistency checker (K-1) for architecture docs vs live codebase."""

from __future__ import annotations

import argparse
from pathlib import Path
import re
import sys

SCRIPT_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPT_DIR))

import badge_stats  # noqa: E402

PLAN_REL = "docs/architecture/UCC_V1_1_TO_V2_0_MASTER_PLAN.md"
M16_REL = "docs/architecture/M16_ARCHITECTURE_PLAN_V1_1.md"
AGENTS_REL = "AGENTS.md"
OLD_PLAN_NAME = "UCC_V1_1_TO_V2_0_MASTER_PLAN_V4_1.md"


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

    triple = re.search(
        r"остаются полностью нетронутыми ровно \*\*`(\d+)\s*[−-]\s*(\d+)\s*[−-]\s*(\d+)\s*=\s*(\d+)`\*\* пунктов \(\*\*(\d+)\s*\+\s*(\d+)\s*\+\s*(\d+)\s*=\s*(\d+)\*\*\)",
        plan_text,
    )
    if not triple:
        errors.append("Missing triple No-Go arithmetic formula in §5.1.1.")
    else:
        tot, rem, down, untouched, u2, d2, r2, tot2 = (int(g) for g in triple.groups())
        if tot != declared_total or tot2 != declared_total:
            errors.append(f"§5.1.1 total ({tot}/{tot2}) != §5.1 declared total ({declared_total}).")
        if tot - rem - down != untouched or u2 + d2 + r2 != tot2 or (u2, d2, r2) != (untouched, down, rem):
            errors.append("§5.1.1 triple No-Go arithmetic does not balance.")

    return errors


def check_repo_consistency(repo_root: Path) -> list[str]:
    errors: list[str] = []
    plan_path = repo_root / PLAN_REL
    if not plan_path.is_file():
        return [f"Missing canonical Master Plan: {PLAN_REL}"]

    plan_text = plan_path.read_text(encoding="utf-8")
    errors.extend(check_dod_arithmetic(plan_text))

    # 1. Check WriteState completeness (no undeclared state referenced in transitions)
    variants = parse_writestate_variants(plan_text)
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

    # 2. Check live D-Bus method/signal parity across Master Plan & M16 plan
    dbus = badge_stats.parse_dbus_interface(
        (repo_root / "crates/ucc-dbus/src/interface.rs").read_text(encoding="utf-8")
    )
    expected_dbus = f"{dbus.methods} D-Bus методов + {dbus.signals} сигналов"
    if expected_dbus not in plan_text:
        errors.append(f"Master Plan missing exact live D-Bus count `{expected_dbus}`.")

    m16_path = repo_root / M16_REL
    if m16_path.is_file():
        m16_text = m16_path.read_text(encoding="utf-8")
        if f"{dbus.methods} D-Bus/IPC методов и {dbus.signals} сигналов" not in m16_text:
            errors.append(f"{M16_REL} out of sync with live D-Bus count ({dbus.methods}/{dbus.signals}).")

    # 3. Check 8 manifests parity in AGENTS.md & Master Plan
    agents_path = repo_root / AGENTS_REL
    if agents_path.is_file():
        agents_text = agents_path.read_text(encoding="utf-8")
        if "syncs all 6 manifests" in agents_text:
            errors.append("AGENTS.md still claims `syncs all 6 manifests` (actual: 8 manifests).")
        if "syncs all 8 manifests" not in agents_text:
            errors.append("AGENTS.md missing `syncs all 8 manifests`.")
    if "8 версионируемых манифестов" not in plan_text and "8 манифестов" not in plan_text:
        errors.append("Master Plan missing `8 манифестов` reference.")

    # 4. Check zero stale references to old versioned filename
    if (repo_root / "docs/architecture" / OLD_PLAN_NAME).exists():
        errors.append(f"Old versioned plan file still exists: docs/architecture/{OLD_PLAN_NAME}")

    scan_paths = [
        repo_root / "README.md",
        repo_root / "README.ru.md",
        repo_root / "AGENTS.md",
        repo_root / "docs/ARCHITECTURE.md",
        repo_root / "docs/AI_AGENT_GUIDE.md",
        repo_root / "docs/rust/MIGRATION_PLAN.md",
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
