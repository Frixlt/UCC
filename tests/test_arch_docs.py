#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Regression tests for scripts/check_arch_docs.py (K-1)."""

from __future__ import annotations

from pathlib import Path
import sys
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

#### 5.1.1. Матрица
остаются полностью нетронутыми ровно **`39 − 1 − 4 = 34`** пунктов (**34 + 4 + 1 = 39**).
"""
        errors = check_arch_docs.check_dod_arithmetic(broken)
        self.assertTrue(any("sum mismatch" in e for e in errors), errors)

    def test_detects_broken_triple_nogo_math(self) -> None:
        broken = """
### 5.1. `UCC v1.2.0 GA` — Simulation Stand & M16 DoD (39 пунктов, Locked Baseline)

1. **A (6):** x
2. **B (5):** x
3. **C (7):** x
4. **D (6):** x
5. **E (8):** x
6. **F (7):** x

#### 5.1.1. Матрица
остаются полностью нетронутыми ровно **`39 − 1 − 3 = 35`** пунктов (**35 + 4 + 1 = 39**).
"""
        errors = check_arch_docs.check_dod_arithmetic(broken)
        self.assertTrue(any("does not balance" in e for e in errors), errors)


if __name__ == "__main__":
    unittest.main()
