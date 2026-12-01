#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Regression tests for scripts/check_arch_docs.py (K-1)."""

from __future__ import annotations

from pathlib import Path
import shutil
import sys
import tempfile
import unittest

REPO_ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO_ROOT / "scripts"))

import check_arch_docs  # noqa: E402


class ArchDocsConsistencyTests(unittest.TestCase):
    def test_live_repo_passes_k1_check(self) -> None:
        errors = check_arch_docs.check_repo_consistency(REPO_ROOT)
        self.assertEqual(errors, [], f"Unexpected K-1 errors: {errors}")

    def test_detects_dod_sum_mismatch(self) -> None:
        broken = """
### 5.1. `UCC v1.2.0 GA` — Simulation Stand & M16 DoD (40 пунктов, Locked Baseline)

1. **A (6):** x
2. **B (5):** x
3. **C (7):** x
4. **D (6):** x
5. **E (8):** x
6. **F (7):** x

#### 5.1.1. Политика гейтов `BLOCKED`
BLOCKED
"""
        errors = check_arch_docs.check_dod_arithmetic(broken)
        self.assertTrue(any("sum mismatch" in e for e in errors), errors)

    def test_detects_scope_pruning_loophole(self) -> None:
        broken = """
### 5.1. `UCC v1.2.0 GA` — Simulation Stand & M16 DoD (39 пунктов, Locked Baseline)

1. **A (6):** x
2. **B (5):** x
3. **C (7):** x
4. **D (6):** x
5. **E (8):** x
6. **F (7):** x

#### 5.1.1. Матрица усечения `Phase 0b No-Go → §5.1`
Удаляется из §5.1: 1 пункт. BLOCKED
"""
        errors = check_arch_docs.check_dod_arithmetic(broken)
        self.assertTrue(any("scope-pruning loophole" in e for e in errors), errors)

    def test_detects_undeclared_state_in_transition(self) -> None:
        variants = {"NotStarted", "Dispatched", "ConfirmedApplied"}
        broken = """
- Transition: Running → UndefinedStateFromFixture.
"""
        errors = check_arch_docs.check_transition_closure(broken, variants)
        self.assertTrue(any("UndefinedStateFromFixture" in e for e in errors), errors)

    def test_detects_missing_mandatory_m16_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            copy_root = Path(tmp) / "repo"
            for rel in check_arch_docs.MANDATORY_FILES:
                dst = copy_root / rel
                dst.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(REPO_ROOT / rel, dst)
            # Remove M16_ARCHITECTURE_PLAN_V1_1.md (previously caused K-1 false-green!)
            (copy_root / check_arch_docs.M16_REL).unlink()
            errors = check_arch_docs.check_repo_consistency(copy_root)
            self.assertTrue(
                any(check_arch_docs.M16_REL in e for e in errors),
                f"Expected missing M16 error, got: {errors}",
            )


if __name__ == "__main__":
    unittest.main()
