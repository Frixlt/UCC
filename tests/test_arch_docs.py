#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Regression & negative tests for scripts/check_arch_docs.py (K-1 design & release-gate)."""

from __future__ import annotations

import copy
from pathlib import Path
import shutil
import subprocess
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


    def _init_git_fixture(self, root: Path, files: dict[str, bytes]) -> None:
        subprocess.run(["git", "init", "-q", str(root)], check=True)
        for rel, content in files.items():
            dst = root / rel
            dst.parent.mkdir(parents=True, exist_ok=True)
            dst.write_bytes(content)
        subprocess.run(["git", "-C", str(root), "add", "."], check=True)

    def test_leak_guard_live_repo_passes(self) -> None:
        errors = check_arch_docs.check_firmware_leak_guard(REPO_ROOT)
        self.assertEqual(errors, [], f"Unexpected Leak-Guard (B5) errors in live repo: {errors}")

    def test_leak_guard_positive_clean_repo_and_cleanroom_stubs(self) -> None:
        asl_stub = b"Scope (\\_SB) { Device (INOU) { Name (_HID, \"INOU0000\") } }\n"
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "clean_repo"
            self._init_git_fixture(
                repo,
                {
                    "src/main.rs": b"fn main() {}\n",
                    "screenshots/ui.png": b"\x89PNG\r\n\x1a\n" + b"\x00" * (70 * 1024),
                    "docs/large_notes.md": b"a" * (70 * 1024),
                    "tools/cleanroom-stubs/inou0000.asl": asl_stub,
                },
            )
            errors = check_arch_docs.check_firmware_leak_guard(repo)
            self.assertEqual(errors, [], f"Expected clean Leak-Guard pass, got: {errors}")

    def test_leak_guard_negative_blocks_rom_aml_and_definition_block(self) -> None:
        leaked_asl = ("Definition" + 'Block ("dsdt.aml", "DSDT", 2, "OEM", "LEAK", 1) {}\n').encode("utf-8")
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "leaked_repo"
            self._init_git_fixture(
                repo,
                {
                    "dumps/ec.rom": b"\x00\x01\x02\x03",
                    "dumps/dsdt.aml": b"DSDT" + b"\x00" * 64,
                    "dumps/ec_dump.raw": b"\x00" + b"\xab" * (70 * 1024),
                    "docs/leaked_asl.txt": leaked_asl,
                },
            )
            errors = check_arch_docs.check_firmware_leak_guard(repo)
            self.assertTrue(any(".rom" in e and "dumps/ec.rom" in e for e in errors), errors)
            self.assertTrue(any(".aml" in e and "dumps/dsdt.aml" in e for e in errors), errors)
            self.assertTrue(any("binary blob > 64 KiB" in e and "dumps/ec_dump.raw" in e for e in errors), errors)
            self.assertTrue(any("DefinitionBlock" in e and "docs/leaked_asl.txt" in e for e in errors), errors)

    def test_leak_guard_negative_blocks_acpi_sig_and_cleanroom_stub_violations(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "leaked_repo_2"
            self._init_git_fixture(
                repo,
                {
                    "dumps/table_without_aml_ext.raw": b"DSDT" + b"\x00" * 64,
                    "tools/cleanroom-stubs/bad_binary.asl": b"\x00\x01\x02\x03binary",
                    "tools/cleanroom-stubs/oversized_stub.asl": b"// clean text\n" * 2000,
                },
            )
            errors = check_arch_docs.check_firmware_leak_guard(repo)
            self.assertTrue(
                any("table_without_aml_ext.raw" in e and "ACPI `DSDT` binary table header" in e for e in errors),
                f"Expected binary ACPI DSDT header rejection, got: {errors}",
            )
            self.assertTrue(
                any("bad_binary.asl" in e and "binary file forbidden" in e for e in errors),
                f"Expected binary cleanroom-stub rejection, got: {errors}",
            )
            self.assertTrue(
                any("oversized_stub.asl" in e and "exceeds 16 KiB limit" in e for e in errors),
                f"Expected >16 KiB cleanroom-stub rejection, got: {errors}",
            )


    def test_leak_guard_negative_blocks_definition_block_and_dsdt_ssdt_in_cleanroom_stubs(self) -> None:
        def_block = ("Definition" + 'Block ("", "CLEAN", 2, "UCC", "STUB", 1) {}\n').encode("utf-8")
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "cleanroom_leaks"
            self._init_git_fixture(
                repo,
                {
                    "tools/cleanroom-stubs/with_defblock.asl": def_block,
                    "tools/cleanroom-stubs/with_dsdt.asl": b"Scope (\\_SB) { // DSDT copy\n}\n",
                    "tools/cleanroom-stubs/with_ssdt.asl": b"Scope (\\_SB) { // ssdt table\n}\n",
                    "tools/cleanroom-stubs/exact_16kib.asl": b"a" * (16 * 1024),
                },
            )
            errors = check_arch_docs.check_firmware_leak_guard(repo)
            self.assertTrue(
                any("with_defblock.asl" in e and "DefinitionBlock" in e for e in errors),
                f"Expected DefinitionBlock rejection in cleanroom-stubs, got: {errors}",
            )
            self.assertTrue(
                any("with_dsdt.asl" in e and "DSDT" in e for e in errors),
                f"Expected DSDT rejection in cleanroom-stubs, got: {errors}",
            )
            self.assertTrue(
                any("with_ssdt.asl" in e and "SSDT" in e for e in errors),
                f"Expected SSDT rejection in cleanroom-stubs, got: {errors}",
            )
            self.assertTrue(
                any("exact_16kib.asl" in e and "16 KiB" in e for e in errors),
                f"Expected exact 16 KiB cleanroom-stub rejection, got: {errors}",
            )

    def test_leak_guard_negative_blocks_disguised_asset_binary_and_untracked_stub(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "bypass_repo"
            self._init_git_fixture(
                repo,
                {
                    "assets/fake_spi_dump.png": b"\x00\x01\x02\x03" + b"\xde\xad\xbe\xef" * (20 * 1024),
                    "assets/raw_blob.raw": b"\x00" * (70 * 1024),
                },
            )
            # Untracked file inside tools/cleanroom-stubs/ must also be scanned.
            untracked = repo / "tools/cleanroom-stubs/untracked_dsdt.asl"
            untracked.parent.mkdir(parents=True, exist_ok=True)
            untracked.write_bytes(b"Scope (\\_SB) { // DSDT leak\n}\n")

            errors = check_arch_docs.check_firmware_leak_guard(repo)
            self.assertTrue(
                any("fake_spi_dump.png" in e and "magic bytes" in e for e in errors),
                f"Expected disguised PNG magic-byte rejection, got: {errors}",
            )
            self.assertTrue(
                any("raw_blob.raw" in e and "allowlisted image" in e for e in errors),
                f"Expected non-image binary rejection in assets/, got: {errors}",
            )
            self.assertTrue(
                any("untracked_dsdt.asl" in e and "DSDT" in e for e in errors),
                f"Expected untracked cleanroom-stub rejection, got: {errors}",
            )

if __name__ == "__main__":
    unittest.main()
