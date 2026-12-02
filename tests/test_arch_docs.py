#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Regression & negative tests for scripts/check_arch_docs.py (K-1 design & release-gate)."""

from __future__ import annotations

import copy
from pathlib import Path
import shutil
import sys
import tempfile
import tomllib
import unittest

REPO_ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO_ROOT / "scripts"))

import check_arch_docs  # noqa: E402


class ArchDocsConsistencyTests(unittest.TestCase):
    def _load_live_toml(self) -> dict:
        return tomllib.loads(
            (REPO_ROOT / check_arch_docs.TRACEABILITY_REL).read_text(encoding="utf-8")
        )

    def _valid_contracts_and_gates(self) -> tuple[set[str], set[str]]:
        contracts = check_arch_docs.parse_contract_ids(
            (REPO_ROOT / check_arch_docs.CONTRACTS_REL).read_text(encoding="utf-8")
        )
        gates = check_arch_docs.parse_roadmap_gates(
            (REPO_ROOT / check_arch_docs.ROADMAP_REL).read_text(encoding="utf-8")
        )
        return contracts, gates

    def test_live_repo_passes_k1_design_check(self) -> None:
        errors = check_arch_docs.check_repo_consistency(REPO_ROOT, mode="design")
        self.assertEqual(errors, [], f"Unexpected K-1 design errors: {errors}")

    def test_live_repo_release_gate_is_blocked_until_evidence_verified(self) -> None:
        errors = check_arch_docs.check_repo_consistency(
            REPO_ROOT, mode="release-gate", target_release="1.2.0"
        )
        self.assertTrue(errors, "Live repo must be BLOCKED on release-gate before evidence is verified.")
        self.assertTrue(any("BLOCKED [1.2.0]" in e for e in errors), errors[:5])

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

    def test_detects_scope_pruning_loophole_and_forbidden_contradictions(self) -> None:
        broken = """
### 5.1. `UCC v1.2.0 GA` — Simulation Stand & M16 DoD (39 пунктов, Locked Baseline)

1. **A (6):** x
2. **B (5):** x
3. **C (7):** x
4. **D (6):** x
5. **E (8):** x
6. **F (7):** x

#### 5.1.1. Матрица усечения `Phase 0b No-Go → §5.1`
Удаляется из §5.1: 1 пункт. UWCC_HB_CLAIM. floor(T). BLOCKED
"""
        errors = check_arch_docs.check_dod_arithmetic(broken)
        self.assertTrue(any("Удаляется из §5.1" in e for e in errors), errors)
        self.assertTrue(any("UWCC_HB_CLAIM" in e for e in errors), errors)
        self.assertTrue(any("floor(T)" in e for e in errors), errors)

    def test_detects_undeclared_state_in_transition(self) -> None:
        variants = {"NotStarted", "Dispatched", "ConfirmedApplied"}
        broken = "- Transition: Running → UndefinedStateFromFixture.\n"
        errors = check_arch_docs.check_transition_closure(broken, variants)
        self.assertTrue(any("UndefinedStateFromFixture" in e for e in errors), errors)

    def test_detects_missing_mandatory_m16_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            copy_root = Path(tmp) / "repo"
            for rel in check_arch_docs.MANDATORY_FILES:
                dst = copy_root / rel
                dst.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(REPO_ROOT / rel, dst)
            (copy_root / check_arch_docs.M16_REL).unlink()
            errors = check_arch_docs.check_repo_consistency(copy_root)
            self.assertTrue(
                any(check_arch_docs.M16_REL in e for e in errors),
                f"Expected missing M16 error, got: {errors}",
            )

    def test_negative_deleting_mandatory_requirement_is_blocked(self) -> None:
        contracts, gates = self._valid_contracts_and_gates()
        data = copy.deepcopy(self._load_live_toml())
        data["requirement"] = [r for r in data["requirement"] if r["id"] != "STAND.TIER2"]
        errors = check_arch_docs.check_traceability_graph(data, contracts, gates)
        self.assertTrue(
            any("STAND.TIER2" in e and "removed" in e for e in errors),
            f"Expected removed requirement error, got: {errors}",
        )

    def test_negative_substituting_gate_id_is_blocked(self) -> None:
        contracts, gates = self._valid_contracts_and_gates()
        data = copy.deepcopy(self._load_live_toml())
        data["requirement"][0]["gate"] = "G-FAKE-GATE"
        errors = check_arch_docs.check_traceability_graph(data, contracts, gates)
        self.assertTrue(
            any("G-FAKE-GATE" in e for e in errors),
            f"Expected unknown gate error, got: {errors}",
        )

    def test_negative_cycle_and_cross_release_dependency_are_blocked(self) -> None:
        contracts, gates = self._valid_contracts_and_gates()
        data = copy.deepcopy(self._load_live_toml())
        by_id = {r["id"]: r for r in data["requirement"]}
        # Inject cross-release dependency: 1.2.0 -> 2.0.0
        by_id["M16.CORE"]["dependencies"] = ["V2.GUI.RUST"]
        # Inject cycle: M16.STATE -> M16.PORTS -> M16.STATE
        by_id["M16.STATE"]["dependencies"] = ["M16.PORTS"]
        by_id["M16.PORTS"]["dependencies"] = ["M16.STATE"]
        errors = check_arch_docs.check_traceability_graph(data, contracts, gates)
        self.assertTrue(any("cross-release dependency" in e for e in errors), errors)
        self.assertTrue(any("dependency cycle" in e for e in errors), errors)

    def test_negative_fake_or_doc_only_evidence_is_blocked_in_release_gate(self) -> None:
        data = copy.deepcopy(self._load_live_toml())
        for req in data["requirement"]:
            if req["release"] == "1.2.0":
                req["status"] = "verified"
                req["evidence_status"] = "verified"
                # Fake / doc-only evidence must be rejected
                req["evidence"] = ["FINAL_ROADMAP.md#g-process", "placeholder-log"]
        errors = check_arch_docs.check_release_evidence_gate(data, "1.2.0")
        self.assertTrue(any("fake or doc-only evidence rejected" in e for e in errors), errors[:5])
        self.assertTrue(any("lacks a verifiable 40-char commit SHA" in e for e in errors), errors[:5])

    def test_release_gate_passes_only_with_verified_sha_evidence(self) -> None:
        data = copy.deepcopy(self._load_live_toml())
        good_sha = "a" * 40
        for req in data["requirement"]:
            if req["release"] == "1.2.0":
                req["status"] = "verified"
                req["evidence_status"] = "verified"
                req["evidence"] = [
                    f"ci-attestation/run-12345@commit:{good_sha} sha256:{'b' * 64}"
                ]
        errors = check_arch_docs.check_release_evidence_gate(data, "1.2.0")
        self.assertEqual(errors, [], f"Expected clean release-gate pass, got: {errors}")

    def test_v2_thermal_pid_requirement_is_locked_and_enforced(self) -> None:
        self.assertIn("V2.THERMAL.PID", check_arch_docs.APPROVED_REQUIREMENT_IDS)
        contracts, gates = self._valid_contracts_and_gates()
        data = copy.deepcopy(self._load_live_toml())
        by_id = {r["id"]: r for r in data["requirement"]}
        self.assertIn("V2.THERMAL.PID", by_id)
        req = by_id["V2.THERMAL.PID"]
        self.assertEqual(req["release"], "2.0.0")
        self.assertEqual(req["gate"], "G-HIL")
        self.assertTrue(
            {"M16.ARBITER", "STAND.PLANT", "V2.HARDWARE"}.issubset(set(req["dependencies"])),
            req["dependencies"],
        )

        removed = copy.deepcopy(data)
        removed["requirement"] = [r for r in removed["requirement"] if r["id"] != "V2.THERMAL.PID"]
        errors = check_arch_docs.check_traceability_graph(removed, contracts, gates)
        self.assertTrue(
            any("V2.THERMAL.PID" in e and "removed" in e for e in errors),
            f"Expected removed requirement error, got: {errors}",
        )


if __name__ == "__main__":
    unittest.main()
