#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Regression & negative tests for scripts/check_arch_docs.py (K-1 design & release-gate)."""

from __future__ import annotations

import contextlib
import copy
import io
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tempfile
import tomllib
import errno
import hashlib
import json
import os
import unittest
from unittest import mock
import zlib

REPO_ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO_ROOT / "scripts"))

import check_arch_docs  # noqa: E402


def _png_chunk(chunk_type: bytes, payload: bytes) -> bytes:
    crc = zlib.crc32(chunk_type + payload) & 0xFFFFFFFF
    return struct.pack(">I", len(payload)) + chunk_type + payload + struct.pack(">I", crc)


def _make_valid_png(width: int = 1, height: int = 1, *, compress_level: int = 9) -> bytes:
    """Build a genuine, minimal valid PNG (IHDR + IDAT + IEND)."""
    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    row = b"\x00" + (b"\x10\x20\x30" * width)
    idat = zlib.compress(row * height, level=compress_level)
    return (
        b"\x89PNG\r\n\x1a\n"
        + _png_chunk(b"IHDR", ihdr)
        + _png_chunk(b"IDAT", idat)
        + _png_chunk(b"IEND", b"")
    )


def _jpeg_sof0(height: int = 1, width: int = 1, nf: int = 1) -> bytes:
    """Build a valid JPEG SOF0 marker segment (seg_len=8+3*Nf, precision=8, non-zero dims)."""
    return b"\xff\xc0" + struct.pack(">HBHHB", 8 + 3 * nf, 8, height, width, nf) + (b"\x01\x11\x00" * nf)


def _jpeg_sos(ns: int = 1) -> bytes:
    """Build a valid JPEG SOS marker segment (seg_len=6+2*Ns)."""
    return (
        b"\xff\xda"
        + struct.pack(">HB", 6 + 2 * ns, ns)
        + (b"\x01\x00" * ns)
        + b"\x00\x3f\x00"
    )


def _jp2_codestream(
    extra: bytes = b"",
    *,
    xsiz: int = 16,
    ysiz: int = 16,
    csiz: int = 3,
    l_siz: int | None = None,
    include_cod: bool = True,
    include_qcd: bool = True,
    include_sot: bool = True,
) -> bytes:
    """Build a minimal JPEG 2000 codestream with SOC + SIZ + COD + QCD + SOT + optional payload + EOC."""
    if l_siz is None:
        l_siz = 38 + 3 * csiz
    siz_body = struct.pack(
        ">HHIIIIIIIIH",
        l_siz,
        0,      # Rsiz
        xsiz,   # Xsiz
        ysiz,   # Ysiz
        0,      # XOsiz
        0,      # YOsiz
        xsiz,   # XTsiz
        ysiz,   # YTsiz
        0,      # XTOsiz
        0,      # YTOsiz
        csiz,   # Csiz
    ) + (b"\x07\x01\x01" * csiz)
    if len(siz_body) < l_siz:
        siz_body += b"\x00" * (l_siz - len(siz_body))
    else:
        siz_body = siz_body[:l_siz]
    markers = b""
    if include_cod:
        markers += b"\xff\x52" + struct.pack(">H", 12) + (b"\x00" * 10)
    if include_qcd:
        markers += b"\xff\x5c" + struct.pack(">H", 4) + (b"\x00" * 2)
    if include_sot:
        markers += b"\xff\x90" + struct.pack(">H", 10) + (b"\x00" * 8)
    return b"\xff\x4f\xff\x51" + siz_body + markers + extra + b"\xff\xd9"


def _copy_minimal_repo_fixture(dst_root: Path, *, include_evidence: bool = True) -> None:
    """Copy the files needed by check_repo_consistency into a temporary repo root."""
    rel_files = (
        *check_arch_docs.MANDATORY_FILES,
        "docs/rust/execution/decisions/ADR-15a-clock-boot-id-and-execution-ports.md",
        "docs/rust/execution/decisions/ADR-15b-sim-runtime-numerics-and-world-snapshot.md",
        "docs/rust/execution/decisions/ADR-16-kernel-deadman-switch-and-os-isolation.md",
        "docs/architecture/PHASE_0B_FEASIBILITY_REPORT.md",
        "crates/ucc-dbus/src/interface.rs",
        check_arch_docs.XTASK_MAIN_REL,
    )
    for rel in rel_files:
        dst = dst_root / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(REPO_ROOT / rel, dst)
    if include_evidence and (REPO_ROOT / "evidence").is_dir():
        shutil.copytree(REPO_ROOT / "evidence", dst_root / "evidence")


class ArchDocsConsistencyTests(unittest.TestCase):
    def setUp(self) -> None:
        super().setUp()
        # Isolate ambient external trust-floor env vars so tests are deterministic in CI.
        clean_env = {
            k: v
            for k, v in os.environ.items()
            if k not in ("UCC_MIN_TRUST_FLOOR_EPOCH", "UCC_TRUST_FLOOR_FILE")
        }
        patcher = mock.patch.dict(os.environ, clean_env, clear=True)
        patcher.start()
        self.addCleanup(patcher.stop)

    _LIVE_TOML: dict
    _LIVE_CONTRACTS: set[str]
    _LIVE_GATES: set[str]
    _live_leak_guard_errors: list[str]

    @classmethod
    def setUpClass(cls) -> None:
        super().setUpClass()
        cls._LIVE_TOML = tomllib.loads(
            (REPO_ROOT / check_arch_docs.TRACEABILITY_REL).read_text(encoding="utf-8")
        )
        cls._LIVE_CONTRACTS = check_arch_docs.parse_contract_ids(
            (REPO_ROOT / check_arch_docs.CONTRACTS_REL).read_text(encoding="utf-8")
        )
        cls._LIVE_GATES = check_arch_docs.parse_roadmap_gates(
            (REPO_ROOT / check_arch_docs.ROADMAP_REL).read_text(encoding="utf-8")
        )
        cls._live_leak_guard_errors = check_arch_docs.check_firmware_leak_guard(REPO_ROOT)

    def _load_live_toml(self) -> dict:
        return copy.deepcopy(self._LIVE_TOML)

    def _valid_contracts_and_gates(self) -> tuple[set[str], set[str]]:
        return set(self._LIVE_CONTRACTS), set(self._LIVE_GATES)

    @contextlib.contextmanager
    def _cached_live_leak_guard(self):
        real_fn = check_arch_docs.check_firmware_leak_guard

        def _wrapper(repo_root: Path, tracked_files: list[str] | None = None) -> list[str]:
            if tracked_files is None and Path(repo_root).resolve() == REPO_ROOT:
                return list(self._live_leak_guard_errors)
            return real_fn(repo_root, tracked_files=tracked_files)

        with mock.patch.object(check_arch_docs, "check_firmware_leak_guard", side_effect=_wrapper):
            yield

    def test_live_repo_passes_k1_design_check(self) -> None:
        with self._cached_live_leak_guard():
            errors = check_arch_docs.check_repo_consistency(REPO_ROOT, mode="design")
        self.assertEqual(errors, [], f"Unexpected K-1 design errors: {errors}")

    def test_live_repo_release_gate_is_blocked_until_evidence_verified(self) -> None:
        anchors_path = REPO_ROOT / check_arch_docs.TRUST_ANCHORS_REL
        self.assertTrue(anchors_path.is_file(), f"Missing live trust anchors: {anchors_path}")
        anchors, anchor_errs = check_arch_docs._load_trust_anchors(anchors_path)
        self.assertEqual(anchor_errs, [], f"Live trust_anchors.json validation errors: {anchor_errs}")
        self.assertTrue(anchors, "Live trust_anchors.json must define at least one signer.")

        with self._cached_live_leak_guard():
            errors = check_arch_docs.check_repo_consistency(
                REPO_ROOT, mode="release-gate", target_release="1.2.0"
            )
        self.assertTrue(errors, "Live repo must be BLOCKED on release-gate before evidence is verified.")
        self.assertTrue(any("BLOCKED [1.2.0]" in e for e in errors), errors[:5])

        verifier_bin = self._resolve_ucc_e6_verify_bin()
        committed_evidence_files = sorted((REPO_ROOT / "evidence").glob("*.evidence.json"))
        if committed_evidence_files:
            if verifier_bin is None:
                if os.environ.get("UCC_E6_VERIFY_BIN", "").strip():
                    self.fail("UCC_E6_VERIFY_BIN set but binary not found or not executable")
                if os.environ.get("CI", "").strip().lower() not in {"", "0", "false", "no"} and os.environ.get("UCC_ALLOW_SKIP_E6_VERIFY") != "1":
                    self.fail(
                        "ucc-e6-verify binary not found in CI "
                        "(set UCC_E6_VERIFY_BIN or explicit opt-out UCC_ALLOW_SKIP_E6_VERIFY=1)"
                    )
                if os.environ.get("UCC_ALLOW_SKIP_E6_VERIFY") != "1":
                    self.skipTest("ucc-e6-verify binary not prebuilt (set UCC_E6_VERIFY_BIN)")
            else:
                for ev_path in committed_evidence_files:
                    rec = json.loads(ev_path.read_text(encoding="utf-8"))
                    signer_id = rec.get("signer_key_id")
                    self.assertIn(signer_id, anchors, f"{ev_path.name}: unknown signer `{signer_id}`")
                    anchor = anchors[signer_id]
                    self.assertEqual(
                        anchor.get("status"),
                        "active",
                        f"{ev_path.name}: signer `{signer_id}` is not active",
                    )
                    ok, verify_err = check_arch_docs._verify_hybrid_pqc_signature_detailed(
                        anchor["ed25519_public_key_hex"],
                        anchor["ml_dsa_87_public_key_hex"],
                        check_arch_docs.canonical_evidence_payload(rec),
                        rec["ed25519_signature_hex"],
                        rec["ml_dsa_87_signature_hex"],
                        repo_root=REPO_ROOT,
                        pqc_verifier_bin=verifier_bin,
                    )
                    self.assertTrue(
                        ok,
                        f"Committed evidence `{ev_path.name}` failed hybrid PQC signature verification: {verify_err}",
                    )

        verified_reqs = [
            req
            for req in self._LIVE_TOML.get("requirement", [])
            if req.get("evidence_status") == "verified"
        ]
        if verified_reqs:
            if (
                verifier_bin is None
                and not os.environ.get("UCC_E6_VERIFY_BIN", "").strip()
                and os.environ.get("UCC_ALLOW_SKIP_E6_VERIFY") == "1"
            ):
                return
            errors_by_release: dict[str, list[str]] = {"1.2.0": errors}
            for req in verified_reqs:
                rel = req["release"]
                if rel not in errors_by_release:
                    with self._cached_live_leak_guard():
                        errors_by_release[rel] = check_arch_docs.check_repo_consistency(
                            REPO_ROOT, mode="release-gate", target_release=rel
                        )
                req_id = req["id"]
                req_errs = [
                    e
                    for e in errors_by_release[rel]
                    if f"`{req_id}`" in e
                    and "!= Git HEAD (exact HEAD or evidence-only ancestor required)." not in e
                ]
                self.assertEqual(
                    req_errs,
                    [],
                    f"Live verified requirement `{req_id}` must have zero non-revision release-gate errors: {req_errs}",
                )

    def test_cli_design_mode_rejects_target_release(self) -> None:
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            with self.assertRaises(SystemExit) as ctx:
                check_arch_docs.main(["--mode", "design", "--target-release", "1.2.0"])
        self.assertEqual(ctx.exception.code, 2)
        self.assertIn("--target-release is only valid with --mode rc-gate or --mode release-gate", stderr.getvalue())

    def test_dynamic_manifest_count_and_parity_enforcement(self) -> None:
        live_count = check_arch_docs.parse_versioned_manifests_count(
            (REPO_ROOT / check_arch_docs.XTASK_MAIN_REL).read_text(encoding="utf-8")
        )
        self.assertEqual(live_count, 10)

        with tempfile.TemporaryDirectory() as tmp:
            copy_root = Path(tmp) / "repo"
            _copy_minimal_repo_fixture(copy_root)
            # Corrupt AGENTS.md to claim stale 9 manifests
            agents_path = copy_root / check_arch_docs.AGENTS_REL
            agents_path.write_text(
                agents_path.read_text(encoding="utf-8").replace(
                    "syncs all 10 manifests", "syncs all 9 manifests"
                ),
                encoding="utf-8",
            )
            errors = check_arch_docs.check_repo_consistency(copy_root, mode="design")
            self.assertTrue(
                any("syncs all 10 manifests" in e for e in errors),
                f"Expected dynamic manifest parity error, got: {errors}",
            )

    def test_dbus_parity_mismatch_is_detected(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            copy_root = Path(tmp) / "repo"
            _copy_minimal_repo_fixture(copy_root)
            plan_path = copy_root / check_arch_docs.PLAN_REL
            plan_path.write_text(
                plan_path.read_text(encoding="utf-8").replace(
                    "D-Bus методов + ", "D-Bus методов + 999"
                ),
                encoding="utf-8",
            )
            errors = check_arch_docs.check_repo_consistency(copy_root, mode="design")
            self.assertTrue(
                any("Master Plan missing exact live D-Bus count" in e for e in errors),
                f"Expected D-Bus parity error, got: {errors}",
            )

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

    def test_chained_transitions_and_rhs_state_sets(self) -> None:
        variants = {"NotStarted", "Dispatched", "ConfirmedApplied"}
        valid_text = (
            "- Transition: Running -> Stopped -> {Healthy, Degraded}\n"
            "- NotStarted -> Dispatched -> {ConfirmedApplied, Stopped}\n"
        )
        self.assertEqual(check_arch_docs.check_transition_closure(valid_text, variants), [])

        chained_bad = "- Transition: Running -> Stopped -> UndeclaredTailState\n"
        errors_chain = check_arch_docs.check_transition_closure(chained_bad, variants)
        self.assertTrue(any("UndeclaredTailState" in e for e in errors_chain), errors_chain)

        rhs_set_bad = "- NotStarted -> {Dispatched, UndeclaredRhsSetState}\n"
        errors_rhs = check_arch_docs.check_transition_closure(rhs_set_bad, variants)
        self.assertTrue(any("UndeclaredRhsSetState" in e for e in errors_rhs), errors_rhs)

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
        data = self._load_live_toml()
        data["requirement"] = [r for r in data["requirement"] if r["id"] != "STAND.TIER2"]
        errors = check_arch_docs.check_traceability_graph(data, contracts, gates)
        self.assertTrue(
            any("STAND.TIER2" in e and "removed" in e for e in errors),
            f"Expected removed requirement error, got: {errors}",
        )

    def test_negative_substituting_gate_id_is_blocked(self) -> None:
        contracts, gates = self._valid_contracts_and_gates()
        data = self._load_live_toml()
        data["requirement"][0]["gate"] = "G-FAKE-GATE"
        errors = check_arch_docs.check_traceability_graph(data, contracts, gates)
        self.assertTrue(
            any("G-FAKE-GATE" in e for e in errors),
            f"Expected unknown gate error, got: {errors}",
        )

    def test_traceability_validates_status_enums_and_acceptance_tests_in_design_mode(self) -> None:
        contracts, gates = self._valid_contracts_and_gates()
        data = self._load_live_toml()
        data["requirement"][0]["status"] = "shipped_maybe"
        data["requirement"][1]["evidence_status"] = "trust_me"
        data["requirement"][2]["acceptance_tests"] = ["valid", "   "]
        data["requirement"][3]["acceptance_tests"] = "not-a-list"
        errors = check_arch_docs.check_traceability_graph(data, contracts, gates)
        self.assertTrue(any("invalid `status`" in e for e in errors), errors)
        self.assertTrue(any("invalid `evidence_status`" in e for e in errors), errors)
        self.assertTrue(
            sum("`acceptance_tests` must be a non-empty list of non-empty strings" in e for e in errors) >= 2,
            errors,
        )

    def test_negative_cycle_and_cross_release_dependency_are_blocked(self) -> None:
        contracts, gates = self._valid_contracts_and_gates()
        data = self._load_live_toml()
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
        data = self._load_live_toml()
        fake_sha = "4" * 40
        for req in data["requirement"]:
            if req["release"] == "1.2.0":
                req["status"] = "verified"
                req["evidence_status"] = "verified"
                # Doc URL containing a 40-char SHA must STILL be rejected and NEVER satisfy digest check
                req["evidence"] = [
                    f"https://github.com/Frixlt/UCC/blob/{fake_sha}/docs/architecture/FINAL_ROADMAP.md#L1-L5",
                    f"https://github.com/Frixlt/UCC/blob/{fake_sha}/docs/rust/MIGRATION_PLAN.md#L10",
                    "README.md#overview",
                    f"https://example.com/blob/{fake_sha}/arbitrary-page.html",
                    "placeholder-log",
                ]
        errors = check_arch_docs.check_release_evidence_gate(data, "1.2.0")
        self.assertTrue(any("fake or doc-only evidence rejected" in e for e in errors), errors[:5])
        self.assertTrue(any("lacks a resolvable signed `.evidence.json` record" in e for e in errors), errors[:5])

    def test_release_gate_rejects_bare_unresolvable_sha_strings(self) -> None:
        data = self._load_live_toml()
        good_sha = "a" * 40
        for req in data["requirement"]:
            if req["release"] == "1.2.0":
                req["status"] = "verified"
                req["evidence_status"] = "verified"
                req["evidence"] = [
                    f"ci-attestation/run-12345@commit:{good_sha} sha256:{'b' * 64}"
                ]
        errors = check_arch_docs.check_release_evidence_gate(data, "1.2.0")
        self.assertTrue(
            any("lacks a resolvable signed `.evidence.json` record" in e for e in errors),
            errors[:5],
        )

    def _resolve_ucc_e6_verify_bin(self) -> Path | None:
        env_bin = os.environ.get("UCC_E6_VERIFY_BIN", "").strip()
        if env_bin:
            cand = Path(env_bin)
            if cand.is_file() and (os.name == "nt" or os.access(cand, os.X_OK)):
                return cand
            if not cand.is_absolute():
                rel_cand = REPO_ROOT / cand
                if rel_cand.is_file() and (os.name == "nt" or os.access(rel_cand, os.X_OK)):
                    return rel_cand
            return None
        ext = ".exe" if os.name == "nt" else ""
        for rel in (
            f"tools/target/sim-mode-a/ucc-e6-verify{ext}",
            f"tools/target/release/ucc-e6-verify{ext}",
            f"tools/target/debug/ucc-e6-verify{ext}",
            f"target/release/ucc-e6-verify{ext}",
            f"target/debug/ucc-e6-verify{ext}",
        ):
            cand = REPO_ROOT / rel
            if cand.is_file() and (os.name == "nt" or os.access(cand, os.X_OK)):
                return cand
        return None

    def _sign_hybrid_via_cli(
        self, verifier_bin: Path, ed_seed_hex: str, ml_seed_hex: str, payload: bytes
    ) -> dict:
        env = dict(os.environ)
        env["UCC_E6_ED25519_SEED_HEX"] = ed_seed_hex
        env["UCC_E6_MLDSA87_SEED_HEX"] = ml_seed_hex
        proc = subprocess.run(
            [str(verifier_bin), "sign-hybrid"],
            input=payload,
            env=env,
            capture_output=True,
            check=True,
            timeout=60,
        )
        return json.loads(proc.stdout.decode("utf-8"))

    def _require_ucc_e6_verify_bin(self) -> Path:
        verifier_bin = self._resolve_ucc_e6_verify_bin()
        if verifier_bin is None:
            if os.environ.get("UCC_E6_VERIFY_BIN", "").strip():
                self.fail("UCC_E6_VERIFY_BIN set but binary not found or not executable")
            if os.environ.get("CI", "").strip().lower() not in {"", "0", "false", "no"} and os.environ.get("UCC_ALLOW_SKIP_E6_VERIFY") != "1":
                self.fail(
                    "ucc-e6-verify binary not found in CI "
                    "(set UCC_E6_VERIFY_BIN or explicit opt-out UCC_ALLOW_SKIP_E6_VERIFY=1)"
                )
            self.skipTest("ucc-e6-verify binary not prebuilt (set UCC_E6_VERIFY_BIN)")
        return verifier_bin

    def test_release_gate_cryptographic_signed_evidence_positive_and_negative(self) -> None:
        verifier_bin = self._require_ucc_e6_verify_bin()

        ed_seed = "42" * 32
        ml_seed = "a4" * 32
        other_ed_seed = "99" * 32
        other_ml_seed = "b9" * 32
        rev = "1" * 40

        probe = self._sign_hybrid_via_cli(verifier_bin, ed_seed, ml_seed, b"probe")
        ed_pub_hex = probe["ed25519_public_key_hex"]
        ml_pub_hex = probe["ml_dsa_87_public_key_hex"]
        fp_hex = probe["key_fingerprint_sha256"]
        self.assertEqual(
            fp_hex, check_arch_docs.compute_hybrid_key_fingerprint(ed_pub_hex, ml_pub_hex)
        )

        def flip_hex(s: str) -> str:
            return ("0" if s[0] != "0" else "1") + s[1:]

        def make_signed_record(
            req_id: str,
            art_rel: str,
            art_bytes: bytes,
            *,
            workflow: str = ".github/workflows/build.yml",
            signer_key_id: str = "ci-release-signer-v3",
            ed_s: str = ed_seed,
            ml_s: str = ml_seed,
            override_req_id: str | None = None,
            override_rev: str | None = None,
            tamper_ed: bool = False,
            tamper_ml: bool = False,
        ) -> dict:
            rec = {
                "schema_version": 3,
                "requirement_id": override_req_id or req_id,
                "target_release": "1.2.0",
                "workflow": workflow,
                "status": "passed",
                "release_revision": override_rev or rev,
                "artifact_path": art_rel,
                "artifact_sha256": hashlib.sha256(art_bytes).hexdigest(),
                "signer_key_id": signer_key_id,
                "signature_algorithm": "hybrid-ed25519-ml-dsa-87",
            }
            payload = check_arch_docs.canonical_evidence_payload(rec)
            signed = self._sign_hybrid_via_cli(verifier_bin, ed_s, ml_s, payload)
            ed_sig = signed["ed25519_signature_hex"]
            ml_sig = signed["ml_dsa_87_signature_hex"]
            if tamper_ed:
                ed_sig = flip_hex(ed_sig)
            if tamper_ml:
                ml_sig = flip_hex(ml_sig)
            rec["ed25519_signature_hex"] = ed_sig
            rec["ml_dsa_87_signature_hex"] = ml_sig
            return rec

        with tempfile.TemporaryDirectory() as tmp:
            tmp_root = Path(tmp) / "repo"
            ev_dir = tmp_root / "evidence"
            ev_dir.mkdir(parents=True)
            art_path = ev_dir / "ci_report.log"
            art_bytes = b"UCC v1.2.0 verified hybrid PQC CI attestation artifact\n"
            art_path.write_bytes(art_bytes)

            anchors_path = ev_dir / "trust_anchors.json"
            anchors_path.write_text(
                json.dumps(
                    {
                        "schema_version": 3,
                        "registry_epoch": 1,
                        "trust_floor_epoch": 1,
                        "signers": [
                            {
                                "key_id": "ci-release-signer-v3",
                                "algorithm": "hybrid-ed25519-ml-dsa-87",
                                "ed25519_public_key_hex": ed_pub_hex,
                                "ml_dsa_87_public_key_hex": ml_pub_hex,
                                "key_fingerprint_sha256": fp_hex,
                                "status": "active",
                                "created_at_epoch": 1,
                                "expires_at_epoch": 1000,
                                "allowed_workflows": [".github/workflows/build.yml"],
                            },
                            {
                                "key_id": "revoked-signer",
                                "algorithm": "hybrid-ed25519-ml-dsa-87",
                                "ed25519_public_key_hex": ed_pub_hex,
                                "ml_dsa_87_public_key_hex": ml_pub_hex,
                                "key_fingerprint_sha256": fp_hex,
                                "status": "revoked",
                                "created_at_epoch": 1,
                                "expires_at_epoch": 1000,
                                "revoked_at_epoch": 1,
                                "allowed_workflows": [".github/workflows/build.yml"],
                            },
                        ],
                    }
                ),
                encoding="utf-8",
            )

            # Use a compact 2-requirement 1.2.0 TOML so hybrid PQC tests run fast while exercising every path.
            data = {
                "requirement": [
                    {
                        "id": "STAND.TRUSTED-E6",
                        "release": "1.2.0",
                        "status": "verified",
                        "evidence_status": "verified",
                        "evidence": ["evidence:evidence/STAND.TRUSTED-E6.evidence.json"],
                    },
                    {
                        "id": "STAND.EVIDENCE",
                        "release": "1.2.0",
                        "status": "verified",
                        "evidence_status": "verified",
                        "evidence": ["evidence:evidence/STAND.EVIDENCE.evidence.json"],
                    },
                ]
            }
            for req in data["requirement"]:
                req_id = req["id"]
                rec = make_signed_record(req_id, "evidence/ci_report.log", art_bytes)
                (ev_dir / f"{req_id}.evidence.json").write_text(json.dumps(rec), encoding="utf-8")

            first_v12_id = "STAND.TRUSTED-E6"
            ev_first = ev_dir / f"{first_v12_id}.evidence.json"

            # 1. Genuine hybrid ML-DSA-87 + Ed25519 signed evidence PASSES
            errors = check_arch_docs.check_release_evidence_gate(
                data, "1.2.0", repo_root=tmp_root, expected_revision=rev, pqc_verifier_bin=verifier_bin
            )
            self.assertEqual(errors, [], f"Expected clean hybrid release-gate pass, got: {errors}")

            # 2. Tampered artifact bytes FAIL
            art_path.write_bytes(b"TAMPERED ARTIFACT\n")
            errs_tampered = check_arch_docs.check_release_evidence_gate(
                data, "1.2.0", repo_root=tmp_root, expected_revision=rev, pqc_verifier_bin=verifier_bin
            )
            self.assertTrue(any("artifact SHA-256 mismatch" in e for e in errs_tampered), errs_tampered)
            art_path.write_bytes(art_bytes)

            # 3. Tampered Ed25519 signature (valid ML-DSA-87) FAILS
            ev_first.write_text(
                json.dumps(make_signed_record(first_v12_id, "evidence/ci_report.log", art_bytes, tamper_ed=True)),
                encoding="utf-8",
            )
            errs_ed = check_arch_docs.check_release_evidence_gate(
                data, "1.2.0", repo_root=tmp_root, expected_revision=rev, pqc_verifier_bin=verifier_bin
            )
            self.assertTrue(any("hybrid ML-DSA-87 + Ed25519 signature verification failed" in e for e in errs_ed), errs_ed)

            # 4. Tampered ML-DSA-87 signature (valid Ed25519) FAILS
            ev_first.write_text(
                json.dumps(make_signed_record(first_v12_id, "evidence/ci_report.log", art_bytes, tamper_ml=True)),
                encoding="utf-8",
            )
            errs_ml = check_arch_docs.check_release_evidence_gate(
                data, "1.2.0", repo_root=tmp_root, expected_revision=rev, pqc_verifier_bin=verifier_bin
            )
            self.assertTrue(any("hybrid ML-DSA-87 + Ed25519 signature verification failed" in e for e in errs_ml), errs_ml)

            # 5. Legacy v1/v2 downgrade & algorithm substitution FAIL
            downgrade = make_signed_record(first_v12_id, "evidence/ci_report.log", art_bytes)
            downgrade["schema_version"] = 2
            downgrade["signature_algorithm"] = "ed25519"
            ev_first.write_text(json.dumps(downgrade), encoding="utf-8")
            errs_down = check_arch_docs.check_release_evidence_gate(
                data, "1.2.0", repo_root=tmp_root, expected_revision=rev, pqc_verifier_bin=verifier_bin
            )
            self.assertTrue(any("legacy v1/v2 downgrade rejected" in e for e in errs_down), errs_down)
            self.assertTrue(any("hybrid-ed25519-ml-dsa-87" in e for e in errs_down), errs_down)

            # 6. Revoked signer FAILS
            ev_first.write_text(
                json.dumps(make_signed_record(first_v12_id, "evidence/ci_report.log", art_bytes, signer_key_id="revoked-signer")),
                encoding="utf-8",
            )
            errs_rev = check_arch_docs.check_release_evidence_gate(
                data, "1.2.0", repo_root=tmp_root, expected_revision=rev, pqc_verifier_bin=verifier_bin
            )
            self.assertTrue(any("is not active" in e for e in errs_rev), errs_rev)

            # 7. Disallowed workflow FAILS
            ev_first.write_text(
                json.dumps(make_signed_record(first_v12_id, "evidence/ci_report.log", art_bytes, workflow=".github/workflows/untrusted.yml")),
                encoding="utf-8",
            )
            errs_wf = check_arch_docs.check_release_evidence_gate(
                data, "1.2.0", repo_root=tmp_root, expected_revision=rev, pqc_verifier_bin=verifier_bin
            )
            self.assertTrue(any("is not authorized for workflow" in e for e in errs_wf), errs_wf)

            # 8. Cross-requirement replay FAILS
            ev_first.write_text(
                json.dumps(make_signed_record(first_v12_id, "evidence/ci_report.log", art_bytes, override_req_id="OTHER.REQ")),
                encoding="utf-8",
            )
            errs_replay = check_arch_docs.check_release_evidence_gate(
                data, "1.2.0", repo_root=tmp_root, expected_revision=rev, pqc_verifier_bin=verifier_bin
            )
            self.assertTrue(any("requirement_id mismatch" in e for e in errs_replay), errs_replay)

            # 9. Untrusted signer & wrong private key FAIL
            ev_first.write_text(
                json.dumps(make_signed_record(first_v12_id, "evidence/ci_report.log", art_bytes, signer_key_id="unknown-signer")),
                encoding="utf-8",
            )
            errs_unknown = check_arch_docs.check_release_evidence_gate(
                data, "1.2.0", repo_root=tmp_root, expected_revision=rev, pqc_verifier_bin=verifier_bin
            )
            self.assertTrue(any("untrusted signer" in e for e in errs_unknown), errs_unknown)

            ev_first.write_text(
                json.dumps(make_signed_record(first_v12_id, "evidence/ci_report.log", art_bytes, ed_s=other_ed_seed, ml_s=other_ml_seed)),
                encoding="utf-8",
            )
            errs_wrong_key = check_arch_docs.check_release_evidence_gate(
                data, "1.2.0", repo_root=tmp_root, expected_revision=rev, pqc_verifier_bin=verifier_bin
            )
            self.assertTrue(any("hybrid ML-DSA-87 + Ed25519 signature verification failed" in e for e in errs_wrong_key), errs_wrong_key)

            # 10. Path traversal & symlink escape FAIL
            outside_file = Path(tmp) / "outside.log"
            outside_file.write_bytes(b"outside")
            self.assertIsNone(check_arch_docs._resolve_repo_relative_file(tmp_root, "../outside.log"))
            if os.name != "nt":
                escape_link = ev_dir / "escape.log"
                escape_link.symlink_to(outside_file)
                self.assertIsNone(check_arch_docs._resolve_repo_relative_file(tmp_root, "evidence/escape.log"))

            # 11. Real Git fixture: HEAD ancestor passes, nonexistent commit fails
            clean_git_env = check_arch_docs._clean_git_env()
            subprocess.run(["git", "init", "-q"], cwd=tmp_root, env=clean_git_env, check=True)
            subprocess.run(["git", "config", "user.email", "test@example.com"], cwd=tmp_root, env=clean_git_env, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=tmp_root, env=clean_git_env, check=True)
            subprocess.run(["git", "add", "evidence/ci_report.log"], cwd=tmp_root, env=clean_git_env, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=tmp_root, env=clean_git_env, check=True)
            head_sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=tmp_root, env=clean_git_env, text=True).strip()
            for req in data["requirement"]:
                req_id = req["id"]
                rec = make_signed_record(req_id, "evidence/ci_report.log", art_bytes, override_rev=head_sha)
                (ev_dir / f"{req_id}.evidence.json").write_text(json.dumps(rec), encoding="utf-8")
            self.assertEqual(
                check_arch_docs.check_release_evidence_gate(data, "1.2.0", repo_root=tmp_root, pqc_verifier_bin=verifier_bin),
                [],
            )
            bad_rev_rec = make_signed_record(first_v12_id, "evidence/ci_report.log", art_bytes, override_rev="f" * 40)
            ev_first.write_text(json.dumps(bad_rev_rec), encoding="utf-8")
            errs_bad_git = check_arch_docs.check_release_evidence_gate(data, "1.2.0", repo_root=tmp_root, pqc_verifier_bin=verifier_bin)
            self.assertTrue(any("!= Git HEAD" in e for e in errs_bad_git), errs_bad_git)

            # Existing commit on an unrelated orphan branch (not an ancestor of HEAD) must also FAIL
            orig_branch = subprocess.check_output(
                ["git", "rev-parse", "--abbrev-ref", "HEAD"], cwd=tmp_root, env=clean_git_env, text=True
            ).strip()
            subprocess.run(["git", "checkout", "-q", "--orphan", "side-orphan"], cwd=tmp_root, env=clean_git_env, check=True)
            (tmp_root / "orphan.txt").write_text("orphan commit\n", encoding="utf-8")
            subprocess.run(["git", "add", "orphan.txt"], cwd=tmp_root, env=clean_git_env, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "orphan"], cwd=tmp_root, env=clean_git_env, check=True)
            orphan_sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=tmp_root, env=clean_git_env, text=True).strip()
            subprocess.run(["git", "checkout", "-q", orig_branch], cwd=tmp_root, env=clean_git_env, check=True)
            orphan_rev_rec = make_signed_record(first_v12_id, "evidence/ci_report.log", art_bytes, override_rev=orphan_sha)
            ev_first.write_text(json.dumps(orphan_rev_rec), encoding="utf-8")
            errs_orphan_git = check_arch_docs.check_release_evidence_gate(data, "1.2.0", repo_root=tmp_root, pqc_verifier_bin=verifier_bin)
            self.assertTrue(
                any("!= Git HEAD" in e for e in errs_orphan_git),
                errs_orphan_git,
            )

    def test_v2_thermal_pid_requirement_is_locked_and_enforced(self) -> None:
        self.assertIn("V2.THERMAL.PID", check_arch_docs.APPROVED_REQUIREMENT_IDS)
        contracts, gates = self._valid_contracts_and_gates()
        data = self._load_live_toml()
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
        clean_git_env = check_arch_docs._clean_git_env()
        subprocess.run(["git", "init", "-q", str(root)], env=clean_git_env, check=True)
        for rel, content in files.items():
            dst = root / rel
            dst.parent.mkdir(parents=True, exist_ok=True)
            dst.write_bytes(content)
        subprocess.run(["git", "-C", str(root), "add", "."], env=clean_git_env, check=True)

    def test_leak_guard_live_repo_passes(self) -> None:
        errors = list(self._live_leak_guard_errors)
        self.assertEqual(errors, [], f"Unexpected Leak-Guard (B5) errors in live repo: {errors}")

    def test_leak_guard_positive_clean_repo_and_cleanroom_stubs(self) -> None:
        ec_op = "Operation" + "Region (EC0, EmbeddedControl, 0x00, 0xFF)"
        asl_stub = (f'Scope (\\_SB) {{ Device (INOU) {{ Name (_HID, "INOU0000") {ec_op} }} }}\n').encode(
            "utf-8"
        )
        valid_large_png = _make_valid_png(160, 160, compress_level=0)
        self.assertGreaterEqual(len(valid_large_png), check_arch_docs.LEAK_GUARD_MAX_BINARY_BYTES)
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "clean_repo"
            self._init_git_fixture(
                repo,
                {
                    "src/main.rs": b"fn main() {}\n",
                    "screenshots/ui.png": valid_large_png,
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
            self.assertTrue(any("binary blob >= 64 KiB" in e and "dumps/ec_dump.raw" in e for e in errors), errors)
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

    def test_leak_guard_hardening_bypass_vectors(self) -> None:
        valid_large_png = _make_valid_png(160, 160, compress_level=0)
        embedded_facp = b"FACP" + struct.pack("<I", 244) + b"\x00" * 64
        png_polyglot = valid_large_png + embedded_facp
        exact_64k_bank = b"\x00" + b"\x55" * (64 * 1024 - 1)
        utf16_asl = (
            "Definition" + 'Block ("leak.aml", "DSDT", 2, "OEM", "LEAK", 1) {}\n'
        ).encode("utf-16-le")
        ec_region_leak = (
            "Scope (\\_SB) { " + "Operation" + "Region (EC0, EmbeddedControl, 0x00, 0xFF) }\n"
        ).encode("utf-8")

        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "hardened_bypass_repo"
            self._init_git_fixture(
                repo,
                {
                    "screenshots/polyglot.png": png_polyglot,
                    "dumps/exact_64k.blob": exact_64k_bank,
                    "dumps/bios.fd": b"ok",
                    "dumps/archive.zip": b"PK",
                    "docs/utf16_leak.txt": utf16_asl,
                    "docs/ec_region.asl": ec_region_leak,
                },
            )
            errors = check_arch_docs.check_firmware_leak_guard(repo)
            self.assertTrue(
                any("screenshots/polyglot.png" in e and "magic bytes" in e for e in errors),
                f"Expected PNG polyglot rejection, got: {errors}",
            )
            self.assertTrue(
                any("screenshots/polyglot.png" in e and "ACPI `FACP` binary table header" in e for e in errors),
                f"Expected embedded FACP rejection, got: {errors}",
            )
            self.assertTrue(
                any("dumps/exact_64k.blob" in e and "binary blob >= 64 KiB" in e for e in errors),
                f"Expected exact 64 KiB rejection, got: {errors}",
            )
            self.assertTrue(
                any("dumps/bios.fd" in e and "`.fd`" in e for e in errors),
                f"Expected .fd extension rejection, got: {errors}",
            )
            self.assertTrue(
                any("dumps/archive.zip" in e and "`.zip`" in e for e in errors),
                f"Expected .zip extension rejection, got: {errors}",
            )
            self.assertTrue(
                any("docs/utf16_leak.txt" in e and "DefinitionBlock" in e for e in errors),
                f"Expected UTF-16LE DefinitionBlock rejection, got: {errors}",
            )
            self.assertTrue(
                any("docs/ec_region.asl" in e and "EmbeddedControl OperationRegion" in e for e in errors),
                f"Expected OperationRegion EmbeddedControl rejection outside cleanroom-stubs, got: {errors}",
            )


    def test_empty_toml_and_zero_matching_requirements_are_blocked(self) -> None:
        # Direct unit checks on check_release_evidence_gate
        for bad_toml in ({}, {"requirement": []}, {"requirement": "not-a-list"}):
            errs = check_arch_docs.check_release_evidence_gate(bad_toml, "1.2.0")
            self.assertTrue(any("BLOCKED [1.2.0]" in e for e in errs), errs)

        only_v2 = {
            "requirement": [
                {
                    "id": "V2.ONLY",
                    "release": "2.0.0",
                    "status": "verified",
                    "evidence_status": "verified",
                    "evidence": [f"ci@commit:{'a' * 40}"],
                }
            ]
        }
        errs_zero = check_arch_docs.check_release_evidence_gate(only_v2, "1.2.0")
        self.assertTrue(
            any("BLOCKED [1.2.0]" in e and "zero requirements matched" in e for e in errs_zero),
            errs_zero,
        )

        # End-to-end empty REQUIREMENTS_TRACEABILITY.toml must NOT bypass design or release-gate checks
        with tempfile.TemporaryDirectory() as tmp:
            copy_root = Path(tmp) / "repo"
            _copy_minimal_repo_fixture(copy_root)
            (copy_root / check_arch_docs.TRACEABILITY_REL).write_text("", encoding="utf-8")

            design_errs = check_arch_docs.check_repo_consistency(copy_root, mode="design")
            self.assertTrue(
                any("must be a list of tables" in e for e in design_errs),
                f"Expected traceability graph error for empty TOML, got: {design_errs}",
            )

            gate_errs = check_arch_docs.check_repo_consistency(
                copy_root, mode="release-gate", target_release="1.2.0"
            )
            self.assertTrue(
                any("BLOCKED [1.2.0]" in e for e in gate_errs),
                f"Expected BLOCKED release-gate error for empty TOML, got: {gate_errs}",
            )

    def test_leak_guard_hardened_png_webp_icns_jpeg_ico_validation(self) -> None:
        # 1. PNG: valid passes; bad CRC32, missing IDAT, and non-standard chunk fail
        valid_png = _make_valid_png(4, 4)
        self.assertTrue(check_arch_docs._is_valid_png_structure(valid_png))

        bad_crc_png = bytearray(valid_png)
        bad_crc_png[-1] ^= 0xFF  # corrupt IEND CRC32
        self.assertFalse(check_arch_docs._is_valid_png_structure(bytes(bad_crc_png)))

        ihdr = struct.pack(">IIBBBBB", 1, 1, 8, 2, 0, 0, 0)
        no_idat_png = (
            b"\x89PNG\r\n\x1a\n"
            + _png_chunk(b"IHDR", ihdr)
            + _png_chunk(b"IEND", b"")
        )
        self.assertFalse(check_arch_docs._is_valid_png_structure(no_idat_png))

        private_chunk_png = (
            b"\x89PNG\r\n\x1a\n"
            + _png_chunk(b"IHDR", ihdr)
            + _png_chunk(b"fAkE", b"hidden-firmware-payload")
            + _png_chunk(b"IDAT", zlib.compress(b"\x00\x10\x20\x30"))
            + _png_chunk(b"IEND", b"")
        )
        self.assertFalse(check_arch_docs._is_valid_png_structure(private_chunk_png))

        # 2. WebP: walk RIFF chunks to exact EOF, require allowlisted FourCCs & valid bitstream headers
        vp8_payload = b"\x10\x00\x00\x9d\x01\x2a\x01\x00\x01\x00"
        webp_body = b"WEBP" + b"VP8 " + struct.pack("<I", len(vp8_payload)) + vp8_payload
        valid_webp = b"RIFF" + struct.pack("<I", len(webp_body)) + webp_body
        self.assertTrue(check_arch_docs._has_valid_image_magic(".webp", valid_webp))
        # Odd-sized VP8L chunk with 0x2f signature and 1-byte RIFF pad passes
        vp8l_payload = b"\x2f\x00\x00\x00\x00"
        odd_webp_body = b"WEBP" + b"VP8L" + struct.pack("<I", len(vp8l_payload)) + vp8l_payload + b"\x00"
        valid_odd_webp = b"RIFF" + struct.pack("<I", len(odd_webp_body)) + odd_webp_body
        self.assertTrue(check_arch_docs._has_valid_image_magic(".webp", valid_odd_webp))
        # Container-wrapping bypass: >=64 KiB raw blob wrapped in VP8X or invalid VP8/VP8L rejected
        big_blob = b"\x55" * (65 * 1024)
        vp8x_blob = b"WEBP" + b"VP8X" + struct.pack("<I", len(big_blob)) + big_blob
        self.assertFalse(
            check_arch_docs._has_valid_image_magic(
                ".webp", b"RIFF" + struct.pack("<I", len(vp8x_blob)) + vp8x_blob
            )
        )
        vp8_blob = b"WEBP" + b"VP8 " + struct.pack("<I", len(big_blob)) + big_blob
        self.assertFalse(
            check_arch_docs._has_valid_image_magic(
                ".webp", b"RIFF" + struct.pack("<I", len(vp8_blob)) + vp8_blob
            )
        )
        anmf_blob = b"WEBP" + b"ANMF" + struct.pack("<I", 16 + len(big_blob)) + b"\x00" * 16 + big_blob
        self.assertFalse(
            check_arch_docs._has_valid_image_magic(
                ".webp", b"RIFF" + struct.pack("<I", len(anmf_blob)) + anmf_blob
            )
        )
        self.assertFalse(check_arch_docs._has_valid_image_magic(".webp", valid_webp + b"trailing"))
        # Container-wrapping bypass: unknown FourCC rejected
        fake_chunk_body = b"WEBP" + b"VP8 " + struct.pack("<I", len(vp8_payload)) + vp8_payload + b"FAKE" + struct.pack("<I", 4) + b"dump"
        self.assertFalse(
            check_arch_docs._has_valid_image_magic(
                ".webp", b"RIFF" + struct.pack("<I", len(fake_chunk_body)) + fake_chunk_body
            )
        )
        # Container-wrapping bypass: no bitstream chunk (EXIF only) rejected
        no_bitstream_body = b"WEBP" + b"EXIF" + struct.pack("<I", 4) + b"abcd"
        self.assertFalse(
            check_arch_docs._has_valid_image_magic(
                ".webp", b"RIFF" + struct.pack("<I", len(no_bitstream_body)) + no_bitstream_body
            )
        )
        # Container-wrapping bypass: raw non-chunk bytes after WEBP header rejected
        raw_webp_body = b"WEBP" + b"not-a-valid-chunk-payload"
        self.assertFalse(
            check_arch_docs._has_valid_image_magic(
                ".webp", b"RIFF" + struct.pack("<I", len(raw_webp_body)) + raw_webp_body
            )
        )

        # 3. ICNS: walk elements to exact EOF, validate allowlisted Apple OSTypes & embedded PNG payloads
        icns_payload = b"is32" + struct.pack(">I", 12) + b"\x00\x01\x02\x03"
        valid_icns = b"icns" + struct.pack(">I", 8 + len(icns_payload)) + icns_payload
        self.assertTrue(check_arch_docs._has_valid_image_magic(".icns", valid_icns))
        # Container-wrapping bypass: arbitrary OSType or >=64 KiB raw blob inside ic07 rejected
        dump_elem = b"DUMP" + struct.pack(">I", 8 + len(big_blob)) + big_blob
        self.assertFalse(
            check_arch_docs._has_valid_image_magic(
                ".icns", b"icns" + struct.pack(">I", 8 + len(dump_elem)) + dump_elem
            )
        )
        raw_ic07_elem = b"ic07" + struct.pack(">I", 8 + len(big_blob)) + big_blob
        self.assertFalse(
            check_arch_docs._has_valid_image_magic(
                ".icns", b"icns" + struct.pack(">I", 8 + len(raw_ic07_elem)) + raw_ic07_elem
            )
        )
        fake_jp2 = b"\x00\x00\x00\x0cjP  \r\n\x87\n" + big_blob
        fake_jp2_elem = b"ic08" + struct.pack(">I", 8 + len(fake_jp2)) + fake_jp2
        self.assertFalse(
            check_arch_docs._has_valid_image_magic(
                ".icns", b"icns" + struct.pack(">I", 8 + len(fake_jp2_elem)) + fake_jp2_elem
            )
        )
        # Valid ICNS with embedded valid PNG passes
        icns_png_elem = b"ic08" + struct.pack(">I", 8 + len(valid_png)) + valid_png
        valid_icns_png = b"icns" + struct.pack(">I", 8 + len(icns_png_elem)) + icns_png_elem
        self.assertTrue(check_arch_docs._has_valid_image_magic(".icns", valid_icns_png))
        self.assertFalse(check_arch_docs._has_valid_image_magic(".icns", valid_icns + b"trailing"))
        # Empty ICNS (0 elements) rejected
        self.assertFalse(check_arch_docs._has_valid_image_magic(".icns", b"icns" + struct.pack(">I", 8)))
        # Non-ASCII OSType rejected
        bad_os_elem = b"\x00\x01\x02\x03" + struct.pack(">I", 12) + b"abcd"
        self.assertFalse(
            check_arch_docs._has_valid_image_magic(
                ".icns", b"icns" + struct.pack(">I", 8 + len(bad_os_elem)) + bad_os_elem
            )
        )
        # Element length < 8 rejected
        short_len_elem = b"ic07" + struct.pack(">I", 4)
        self.assertFalse(
            check_arch_docs._has_valid_image_magic(
                ".icns", b"icns" + struct.pack(">I", 8 + len(short_len_elem)) + short_len_elem
            )
        )
        # Corrupt embedded PNG inside ICNS rejected
        bad_png_elem = b"ic08" + struct.pack(">I", 8 + len(bad_crc_png)) + bytes(bad_crc_png)
        self.assertFalse(
            check_arch_docs._has_valid_image_magic(
                ".icns", b"icns" + struct.pack(">I", 8 + len(bad_png_elem)) + bad_png_elem
            )
        )

        # 4. JPEG: walk markers & require SOF, SOS, and EOI at exact EOF
        valid_jpeg = (
            b"\xff\xd8"
            + b"\xff\xe0" + struct.pack(">H", 4) + b"\x00\x01"
            + _jpeg_sof0()
            + _jpeg_sos()
            + b"\x11\x22\xff\x00\x33\xff\xd0\x44"
            + b"\xff\xd9"
        )
        self.assertTrue(check_arch_docs._has_valid_image_magic(".jpg", valid_jpeg))
        self.assertTrue(check_arch_docs._has_valid_image_magic(".jpeg", valid_jpeg))
        self.assertFalse(check_arch_docs._has_valid_image_magic(".jpg", valid_jpeg + b"\x00"))
        self.assertFalse(check_arch_docs._has_valid_image_magic(".jpg", valid_jpeg[:-2]))
        # Container-wrapping bypass: SOI + APP0/COM + EOI (no SOF/SOS) rejected
        jpeg_no_sof_sos = b"\xff\xd8" + b"\xff\xfe" + struct.pack(">H", 6) + b"dump" + b"\xff\xd9"
        self.assertFalse(check_arch_docs._has_valid_image_magic(".jpg", jpeg_no_sof_sos))
        # Missing SOF rejected
        jpeg_no_sof = (
            b"\xff\xd8"
            + _jpeg_sos()
            + b"\x11\x22"
            + b"\xff\xd9"
        )
        self.assertFalse(check_arch_docs._has_valid_image_magic(".jpg", jpeg_no_sof))
        # Missing SOS rejected
        jpeg_no_sos = (
            b"\xff\xd8"
            + _jpeg_sof0()
            + b"\xff\xd9"
        )
        self.assertFalse(check_arch_docs._has_valid_image_magic(".jpg", jpeg_no_sos))

        # 5. ICO: ICONDIR entry bounds, entry payload validation (PNG or DIB), non-overlapping spans, and EOF coverage
        entry1_data = valid_png
        # Valid 2x2 32-bpp DIB (biHeight=4 for XOR+AND): 40 + 2*2*4 (XOR) + 2*4 (AND) = 64 bytes
        entry2_data = struct.pack("<IiiHHIIiiII", 40, 2, 4, 1, 32, 0, 24, 0, 0, 0, 0) + b"\x22" * 24
        dir_end = 6 + 2 * 16
        e1_off = dir_end
        e2_off = dir_end + len(entry1_data)
        valid_ico = (
            struct.pack("<HHH", 0, 1, 2)
            + struct.pack("<BBBBHHII", 16, 16, 0, 0, 1, 32, len(entry1_data), e1_off)
            + struct.pack("<BBBBHHII", 32, 32, 0, 0, 1, 32, len(entry2_data), e2_off)
            + entry1_data
            + entry2_data
        )
        self.assertTrue(check_arch_docs._has_valid_image_magic(".ico", valid_ico))
        # Container-wrapping bypass: arbitrary raw payload inside ICO entry rejected
        raw_entry = b"FIRMWARE_DUMP_PAYLOAD_" + b"\x00" * 32
        raw_ico = (
            struct.pack("<HHH", 0, 1, 1)
            + struct.pack("<BBBBHHII", 16, 16, 0, 0, 1, 32, len(raw_entry), 22)
            + raw_entry
        )
        self.assertFalse(check_arch_docs._has_valid_image_magic(".ico", raw_ico))
        # Truncated DIB header (< 40 bytes) rejected
        short_dib = struct.pack("<I", 40) + b"\x00" * 24
        short_dib_ico = (
            struct.pack("<HHH", 0, 1, 1)
            + struct.pack("<BBBBHHII", 16, 16, 0, 0, 1, 32, len(short_dib), 22)
            + short_dib
        )
        self.assertFalse(check_arch_docs._has_valid_image_magic(".ico", short_dib_ico))
        # Corrupt PNG inside ICO entry rejected
        bad_png_ico = (
            struct.pack("<HHH", 0, 1, 1)
            + struct.pack("<BBBBHHII", 16, 16, 0, 0, 1, 32, len(bad_crc_png), 22)
            + bytes(bad_crc_png)
        )
        self.assertFalse(check_arch_docs._has_valid_image_magic(".ico", bad_png_ico))
        # Large trailing payload rejected
        self.assertFalse(check_arch_docs._has_valid_image_magic(".ico", valid_ico + b"\xaa" * 128))
        # Overlapping entries rejected
        overlap_ico = (
            struct.pack("<HHH", 0, 1, 2)
            + struct.pack("<BBBBHHII", 16, 16, 0, 0, 1, 32, len(entry1_data), e1_off)
            + struct.pack("<BBBBHHII", 32, 32, 0, 0, 1, 32, len(entry2_data), e1_off + 4)
            + entry1_data
            + entry2_data
        )
        self.assertFalse(check_arch_docs._has_valid_image_magic(".ico", overlap_ico))
        # Out-of-bounds entry rejected
        oob_ico = (
            struct.pack("<HHH", 0, 1, 1)
            + struct.pack("<BBBBHHII", 16, 16, 0, 0, 1, 32, 500, 22)
            + b"\x00" * 32
        )
        self.assertFalse(check_arch_docs._has_valid_image_magic(".ico", oob_ico))
        # Container-wrapping bypass: >=64 KiB raw dump wrapped behind fake biSize=40 DIB header rejected
        fake_dib_blob = struct.pack("<I", 40) + b"\x22" * 36 + big_blob
        fake_dib_ico = (
            struct.pack("<HHH", 0, 1, 1)
            + struct.pack("<BBBBHHII", 16, 16, 0, 0, 1, 32, len(fake_dib_blob), 22)
            + fake_dib_blob
        )
        self.assertFalse(check_arch_docs._has_valid_image_magic(".ico", fake_dib_ico))
        # _has_valid_image_magic respects check_acpi=True uniformly for .jpg and .webp
        acpi_hdr = b"DSDT" + struct.pack("<I", 36) + b"\x00" * 28
        webp_with_acpi_body = (
            b"WEBP"
            + b"VP8 " + struct.pack("<I", len(vp8_payload)) + vp8_payload
            + b"EXIF" + struct.pack("<I", len(acpi_hdr)) + acpi_hdr
        )
        webp_with_acpi = b"RIFF" + struct.pack("<I", len(webp_with_acpi_body)) + webp_with_acpi_body
        self.assertTrue(check_arch_docs._has_valid_image_magic(".webp", webp_with_acpi, check_acpi=False))
        self.assertFalse(check_arch_docs._has_valid_image_magic(".webp", webp_with_acpi, check_acpi=True))
        jpg_with_acpi = (
            b"\xff\xd8"
            + b"\xff\xfe" + struct.pack(">H", 2 + len(acpi_hdr)) + acpi_hdr
            + _jpeg_sof0()
            + _jpeg_sos()
            + b"\x11\x22"
            + b"\xff\xd9"
        )
        self.assertTrue(check_arch_docs._has_valid_image_magic(".jpg", jpg_with_acpi, check_acpi=False))
        self.assertFalse(check_arch_docs._has_valid_image_magic(".jpg", jpg_with_acpi, check_acpi=True))

    def test_leak_guard_blocks_new_archive_extensions_and_numeric_ec_operation_region(self) -> None:
        numeric_ec_0x03 = (
            "Scope (\\_SB) { " + "Operation" + "Region (EC0, 0x03, 0x00, 0xFF) }\n"
        ).encode("utf-8")
        numeric_ec_3 = (
            "Scope (\\_SB) { " + "Operation" + "Region (EC1, 3, 0x00, 0xFF) }\n"
        ).encode("utf-8")
        numeric_ec_octal_03 = (
            "Scope (\\_SB) { " + "Operation" + "Region (EC2, 03, 0x00, 0xFF) }\n"
        ).encode("utf-8")
        non_ec_sysmem_len3 = (
            "Scope (\\_SB) { " + "Operation" + "Region (MMIO, SystemMemory, 0xFED00000, 3) }\n"
        ).encode("utf-8")
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "archive_and_numeric_ec_repo"
            self._init_git_fixture(
                repo,
                {
                    "dumps/a.bz2": b"BZ",
                    "dumps/b.lz4": b"LZ4",
                    "dumps/c.lzma": b"LZMA",
                    "dumps/d.rar": b"Rar!",
                    "dumps/e.cab": b"MSCF",
                    "docs/ec_hex.asl": numeric_ec_0x03,
                    "docs/ec_dec.asl": numeric_ec_3,
                    "docs/ec_octal.asl": numeric_ec_octal_03,
                    "docs/mmio_len3.asl": non_ec_sysmem_len3,
                },
            )
            errors = check_arch_docs.check_firmware_leak_guard(repo)
            for ext in (".bz2", ".lz4", ".lzma", ".rar", ".cab"):
                self.assertTrue(
                    any(f"`{ext}`" in e for e in errors),
                    f"Expected {ext} rejection, got: {errors}",
                )
            self.assertTrue(
                any("docs/ec_hex.asl" in e and "EmbeddedControl OperationRegion" in e for e in errors),
                errors,
            )
            self.assertTrue(
                any("docs/ec_dec.asl" in e and "EmbeddedControl OperationRegion" in e for e in errors),
                errors,
            )
            self.assertTrue(
                any("docs/ec_octal.asl" in e and "EmbeddedControl OperationRegion" in e for e in errors),
                errors,
            )
            self.assertFalse(
                any("docs/mmio_len3.asl" in e for e in errors),
                f"Non-EC SystemMemory OperationRegion with length 3 should not false-positive: {errors}",
            )

    def test_release_gate_rejects_md_followed_by_commit_annotation(self) -> None:
        sha = "c" * 40
        for bad_ev in (
            f"README.md (commit:{sha})",
            f"README.md@commit:{sha}",
            f"[README.md](commit:{sha})",
        ):
            data = self._load_live_toml()
            for req in data["requirement"]:
                if req["release"] == "1.2.0":
                    req["status"] = "verified"
                    req["evidence_status"] = "verified"
                    req["evidence"] = [bad_ev]
            errors = check_arch_docs.check_release_evidence_gate(data, "1.2.0")
            self.assertTrue(
                any("fake or doc-only evidence rejected" in e for e in errors),
                f"Expected doc-only rejection for {bad_ev!r}, got: {errors[:5]}",
            )
            self.assertTrue(
                any("lacks a resolvable signed `.evidence.json` record" in e for e in errors),
                f"Expected missing signed .evidence.json error for {bad_ev!r}, got: {errors[:5]}",
            )
        # .md5 and .mdx are unaffected by DOC_PATH_SUFFIX_RE
        self.assertIsNone(check_arch_docs.DOC_PATH_SUFFIX_RE.search("checksums.md5"))
        self.assertIsNone(check_arch_docs.DOC_PATH_SUFFIX_RE.search("guide.mdx"))

    def test_transition_closure_handles_bold_states_and_standalone_rhs(self) -> None:
        variants = {"NotStarted", "Dispatched", "ConfirmedApplied"}
        valid_text = (
            "- **NotStarted** → **Dispatched**\n"
            "- NotStarted **или** → **ConfirmedApplied**\n"
        )
        self.assertEqual(check_arch_docs.check_transition_closure(valid_text, variants), [])

        bold_bad = "- **NotStarted** → **UndeclaredBoldState**\n"
        errs_bold = check_arch_docs.check_transition_closure(bold_bad, variants)
        self.assertTrue(any("UndeclaredBoldState" in e for e in errs_bold), errs_bold)

        rhs_bad = "- NotStarted **или** → UndeclaredAfterOrState\n"
        errs_rhs = check_arch_docs.check_transition_closure(rhs_bad, variants)
        self.assertTrue(any("UndeclaredAfterOrState" in e for e in errs_rhs), errs_rhs)

    def test_check_repo_consistency_validates_mode_and_design_target_release(self) -> None:
        bad_mode_errs = check_arch_docs.check_repo_consistency(REPO_ROOT, mode="bogus")
        self.assertTrue(any("Unsupported mode" in e for e in bad_mode_errs), bad_mode_errs)

        design_with_rel_errs = check_arch_docs.check_repo_consistency(
            REPO_ROOT, mode="design", target_release="1.2.0"
        )
        self.assertTrue(
            any("target_release" in e and "release-gate" in e for e in design_with_rel_errs),
            design_with_rel_errs,
        )

    def test_release_gate_auto_routing_for_rc_and_ga_versions(self) -> None:
        # Prerelease tags >= 1.2.0-rc.* route to rc-gate (NOT design) per F-50.
        self.assertEqual(
            check_arch_docs.resolve_release_gate_routing("1.2.0-rc.1"),
            ("rc-gate", "1.2.0", True),
        )
        self.assertEqual(
            check_arch_docs.resolve_release_gate_routing("v1.2.0-rc.1"),
            ("rc-gate", "1.2.0", True),
        )
        self.assertEqual(
            check_arch_docs.resolve_release_gate_routing("1.3.0-rc.1"),
            ("rc-gate", "1.3.0", True),
        )
        self.assertEqual(
            check_arch_docs.resolve_release_gate_routing("2.0.0-alpha.1"),
            ("rc-gate", "2.0.0", True),
        )
        self.assertEqual(
            check_arch_docs.resolve_release_gate_routing("1.1.3-rc.1"),
            ("design", None, True),
        )
        # Final GA tags >= 1.2.0 must strictly enforce release-gate.
        self.assertEqual(
            check_arch_docs.resolve_release_gate_routing("1.2.0"),
            ("release-gate", "1.2.0", False),
        )
        self.assertEqual(
            check_arch_docs.resolve_release_gate_routing("v1.2.0"),
            ("release-gate", "1.2.0", False),
        )
        self.assertEqual(
            check_arch_docs.resolve_release_gate_routing("1.2.9"),
            ("release-gate", "1.2.0", False),
        )
        self.assertEqual(
            check_arch_docs.resolve_release_gate_routing("1.3.0"),
            ("release-gate", "1.3.0", False),
        )
        self.assertEqual(
            check_arch_docs.resolve_release_gate_routing("1.10.0"),
            ("release-gate", "1.3.0", False),
        )
        self.assertEqual(
            check_arch_docs.resolve_release_gate_routing("2.0.0"),
            ("release-gate", "2.0.0", False),
        )
        # Pre-1.2 maintenance versions stay on K-1 design.
        self.assertEqual(
            check_arch_docs.resolve_release_gate_routing("1.1.3"),
            ("design", None, False),
        )
        # Malformed versions (including SemVer 2.0.0 §9 leading zeroes) must fail closed.
        for bad in ("", "v1.2", "1.2.0-", "main", "1.2.0..1", "1.2.0-01", "1.2.0-rc.01"):
            with self.assertRaises(ValueError):
                check_arch_docs.resolve_release_gate_routing(bad)

        # End-to-end CLI routing on live repo with captured stdout/stderr assertions.
        # Phase 2 fail-closed rc-gate: without matching revision & ucc-e6-verify it fails closed;
        # with matching expected_revision and verified PQC signature it passes RC gate.
        live_ev = json.loads((REPO_ROOT / "evidence" / "M16.CORE.evidence.json").read_text(encoding="utf-8"))
        live_ev_sha = live_ev.get("tested_source_tree_sha") or live_ev["source_tree_sha"]
        with self._cached_live_leak_guard():
            out_rc_fail, err_rc_fail = io.StringIO(), io.StringIO()
            with contextlib.redirect_stdout(out_rc_fail), contextlib.redirect_stderr(err_rc_fail):
                rc_fail_exit = check_arch_docs.main(
                    ["--repo-root", str(REPO_ROOT), "--mode", "auto", "--release-version", "v1.2.0-rc.1"]
                )
            self.assertEqual(rc_fail_exit, 1, "rc-gate must fail closed without matching revision / verifier")
            self.assertIn("RC-gate evidence check", err_rc_fail.getvalue())

            out_rc, err_rc = io.StringIO(), io.StringIO()
            with mock.patch.object(
                check_arch_docs, "_verify_hybrid_pqc_signature_detailed", return_value=(True, None)
            ), contextlib.redirect_stdout(out_rc), contextlib.redirect_stderr(err_rc):
                rc_exit = check_arch_docs.main(
                    [
                        "--repo-root", str(REPO_ROOT),
                        "--mode", "auto",
                        "--release-version", "v1.2.0-rc.1",
                        "--expected-revision", live_ev_sha,
                    ]
                )
            self.assertEqual(rc_exit, 0, f"v1.2.0-rc.1 must pass fail-closed RC gate: {err_rc.getvalue()}")
            self.assertIn("prerelease staging for v1.2.0-rc.1", out_rc.getvalue())

            out_ga, err_ga = io.StringIO(), io.StringIO()
            with contextlib.redirect_stdout(out_ga), contextlib.redirect_stderr(err_ga):
                ga_exit = check_arch_docs.main(
                    ["--repo-root", str(REPO_ROOT), "--mode", "auto", "--release-version", "v1.2.0"]
                )
        self.assertEqual(ga_exit, 1)
        self.assertIn("BLOCKED [1.2.0]", err_ga.getvalue())

        out_bad, err_bad = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out_bad), contextlib.redirect_stderr(err_bad):
            bad_exit = check_arch_docs.main(
                ["--repo-root", str(REPO_ROOT), "--mode", "auto", "--release-version", "not-a-semver"]
            )
        self.assertEqual(bad_exit, 1)
        self.assertIn("invalid semantic release version", err_bad.getvalue())

        # Conflicting CLI flags & empty --trust-anchors must fail closed with SystemExit(2).
        for bad_argv in (
            ["--mode", "auto"],
            ["--mode", "auto", "--release-version", "1.2.0", "--target-release", "1.2.0"],
            ["--mode", "design", "--release-version", "1.2.0"],
            ["--mode", "release-gate", "--target-release", "1.2.0", "--release-version", "1.2.0"],
            ["--mode", "auto", "--release-version", "1.2.0", "--trust-anchors", ""],
        ):
            with contextlib.redirect_stderr(io.StringIO()):
                with self.assertRaises(SystemExit) as cm:
                    check_arch_docs.main(bad_argv)
            self.assertEqual(cm.exception.code, 2, f"expected exit 2 for {bad_argv}")



    def test_release_gate_non_crypto_guards_always_run(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_root = Path(tmp) / "repo"
            ev_dir = tmp_root / "evidence"
            ev_dir.mkdir(parents=True)
            outside = Path(tmp) / "outside.log"
            outside.write_bytes(b"outside")
            self.assertIsNone(check_arch_docs._resolve_repo_relative_file(tmp_root, "../outside.log"))
            if os.name != "nt":
                escape_link = ev_dir / "escape.log"
                escape_link.symlink_to(outside)
                self.assertIsNone(check_arch_docs._resolve_repo_relative_file(tmp_root, "evidence/escape.log"))

            for legacy_ver in (1, 2):
                anchors_path = ev_dir / f"anchors_v{legacy_ver}.json"
                anchors_path.write_text(json.dumps({"schema_version": legacy_ver, "signers": []}), encoding="utf-8")
                anchors, errs = check_arch_docs._load_trust_anchors(anchors_path)
                self.assertEqual(anchors, {})
                self.assertTrue(any("expected 3" in e for e in errs), errs)

        with contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit) as cm:
                check_arch_docs.main(["--mode", "auto", "--release-version", "1.2.0", "--pqc-verifier", ""])
        self.assertEqual(cm.exception.code, 2)

    def test_load_trust_anchors_and_release_gate_negative_guards(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root_dir = Path(tmp)
            ev_dir = root_dir / "evidence"
            ev_dir.mkdir(parents=True)
            anchors_path = ev_dir / "trust_anchors.json"

            # Duplicate key_id rejected
            fp0 = check_arch_docs.compute_hybrid_key_fingerprint("00" * 32, "00" * 2592)
            fp1 = check_arch_docs.compute_hybrid_key_fingerprint("11" * 32, "11" * 2592)
            dup_anchor = {
                "schema_version": 3,
                "registry_epoch": 1,
                "trust_floor_epoch": 1,
                "signers": [
                    {
                        "key_id": "k1",
                        "algorithm": "hybrid-ed25519-ml-dsa-87",
                        "ed25519_public_key_hex": "00" * 32,
                        "ml_dsa_87_public_key_hex": "00" * 2592,
                        "key_fingerprint_sha256": fp0,
                        "status": "active",
                        "created_at_epoch": 1,
                        "expires_at_epoch": 1000,
                        "allowed_workflows": ["ci-release"],
                    },
                    {
                        "key_id": "k1",
                        "algorithm": "hybrid-ed25519-ml-dsa-87",
                        "ed25519_public_key_hex": "11" * 32,
                        "ml_dsa_87_public_key_hex": "11" * 2592,
                        "key_fingerprint_sha256": fp1,
                        "status": "active",
                        "created_at_epoch": 1,
                        "expires_at_epoch": 1000,
                        "allowed_workflows": ["ci-release"],
                    },
                ],
            }
            anchors_path.write_text(json.dumps(dup_anchor), encoding="utf-8")
            _, errs = check_arch_docs._load_trust_anchors(anchors_path)
            self.assertTrue(any("duplicate" in e.lower() for e in errs), f"got {errs}")

            # Fingerprint mismatch rejected
            fp2 = check_arch_docs.compute_hybrid_key_fingerprint("aa" * 32, "bb" * 2592)
            base_signer = {
                "key_id": "k2",
                "algorithm": "hybrid-ed25519-ml-dsa-87",
                "ed25519_public_key_hex": "aa" * 32,
                "ml_dsa_87_public_key_hex": "bb" * 2592,
                "key_fingerprint_sha256": fp2,
                "status": "active",
                "created_at_epoch": 1,
                "expires_at_epoch": 1000,
                "allowed_workflows": ["ci-release"],
            }
            anchors_path.write_text(
                json.dumps({"schema_version": 3, "registry_epoch": 1, "trust_floor_epoch": 1, "signers": [{**base_signer, "key_fingerprint_sha256": "ff" * 32}]}),
                encoding="utf-8",
            )
            _, errs = check_arch_docs._load_trust_anchors(anchors_path)
            self.assertTrue(any("fingerprint" in e.lower() for e in errs), f"got {errs}")

            # Invalid status rejected
            anchors_path.write_text(
                json.dumps({"schema_version": 3, "registry_epoch": 1, "trust_floor_epoch": 1, "signers": [{**base_signer, "status": "bogus-status"}]}),
                encoding="utf-8",
            )
            _, errs = check_arch_docs._load_trust_anchors(anchors_path)
            self.assertTrue(any("status" in e.lower() for e in errs), f"got {errs}")

            # Invalid allowed_workflows rejected
            anchors_path.write_text(
                json.dumps({"schema_version": 3, "registry_epoch": 1, "trust_floor_epoch": 1, "signers": [{**base_signer, "allowed_workflows": [123]}]}),
                encoding="utf-8",
            )
            _, errs = check_arch_docs._load_trust_anchors(anchors_path)
            self.assertTrue(any("allowed_workflows" in e.lower() for e in errs), f"got {errs}")

            # Non-list dependencies in traceability graph must return diagnostic error, not TypeError
            trace_toml = '''
[[requirement]]
id = "REQ.BAD"
title = "Bad deps"
release = "1.2.0"
status = "planned"
mandatory = true
owner = "agent4"
dependencies = 123
acceptance_tests = ["test_x"]
'''
            parsed = check_arch_docs.tomllib.loads(trace_toml)
            errs = check_arch_docs.check_traceability_graph(parsed, set(), set())
            self.assertTrue(any("dependencies" in e for e in errs))

            # Unhashable nested TOML elements must return diagnostic errors, not TypeError
            unhashable_toml = '''
[[requirement]]
id = "REQ.UNHASH"
title = "Unhashable fields"
release = {}
status = []
evidence_status = {}
gate = []
invariants = [["C01"]]
dependencies = [["M16.CORE"], {}]
acceptance_tests = ["test_x"]
'''
            parsed_unhash = check_arch_docs.tomllib.loads(unhashable_toml)
            errs_unhash = check_arch_docs.check_traceability_graph(parsed_unhash, {"C01"}, {"G-SIM"})
            self.assertTrue(any("depends on unknown requirement" in e for e in errs_unhash))

    def test_resolve_pqc_verifier_cmd_env_and_sim_mode_a(self) -> None:
        with tempfile.TemporaryDirectory(prefix="ucc-pqc-resolve-") as td:
            fake_repo = Path(td)
            exe_suffix = ".exe" if os.name == "nt" else ""
            sim_bin = fake_repo / f"tools/target/sim-mode-a/ucc-e6-verify{exe_suffix}"
            sim_bin.parent.mkdir(parents=True, exist_ok=True)
            sim_bin.write_bytes(b"#!/bin/sh\nexit 0\n")
            sim_bin.chmod(0o755)
            custom_bin = fake_repo / f"bin/custom-verify{exe_suffix}"
            custom_bin.parent.mkdir(parents=True, exist_ok=True)
            custom_bin.write_bytes(b"#!/bin/sh\nexit 0\n")
            custom_bin.chmod(0o755)
            non_exec_bin = fake_repo / "bin/non-exec-verify"
            non_exec_bin.write_bytes(b"not executable\n")
            non_exec_bin.chmod(0o644)

            def _mock_access(p: object, mode: int) -> bool:
                try:
                    st = Path(p).stat()
                except OSError:
                    return False
                if mode & os.X_OK:
                    return bool(st.st_mode & 0o111)
                return True

            prev = os.environ.get("UCC_E6_VERIFY_BIN")
            try:
                with mock.patch.object(check_arch_docs.os, "access", side_effect=_mock_access):
                    os.environ.pop("UCC_E6_VERIFY_BIN", None)
                    self.assertEqual(
                        check_arch_docs._resolve_pqc_verifier_cmd(fake_repo, None),
                        [str(sim_bin)],
                    )
                    self.assertEqual(
                        check_arch_docs._resolve_pqc_verifier_cmd(fake_repo, custom_bin),
                        [str(custom_bin)],
                    )
                    if os.name != "nt":
                        self.assertIsNone(
                            check_arch_docs._resolve_pqc_verifier_cmd(fake_repo, non_exec_bin)
                        )
                    os.environ["UCC_E6_VERIFY_BIN"] = f"bin/custom-verify{exe_suffix}"
                    self.assertEqual(
                        check_arch_docs._resolve_pqc_verifier_cmd(fake_repo, None),
                        [str(custom_bin)],
                    )
                    if os.name != "nt":
                        os.environ["UCC_E6_VERIFY_BIN"] = "bin/non-exec-verify"
                        self.assertIsNone(
                            check_arch_docs._resolve_pqc_verifier_cmd(fake_repo, None)
                        )
                    os.environ["UCC_E6_VERIFY_BIN"] = "bin/does-not-exist"
                    self.assertIsNone(
                        check_arch_docs._resolve_pqc_verifier_cmd(fake_repo, None)
                    )
                    os.environ.pop("UCC_E6_VERIFY_BIN", None)
                    if os.name != "nt":
                        sim_bin.chmod(0o644)
                        self.assertIsNone(
                            check_arch_docs._resolve_pqc_verifier_cmd(fake_repo, None)
                        )
            finally:
                if prev is None:
                    os.environ.pop("UCC_E6_VERIFY_BIN", None)
                else:
                    os.environ["UCC_E6_VERIFY_BIN"] = prev

    def test_open_file_nofollow_rejects_dotdot_and_windows_fallback_symlink(self) -> None:
        with tempfile.TemporaryDirectory(prefix="ucc-nofollow-") as td:
            root = Path(td).resolve() / "root"
            root.mkdir()
            outside = Path(td).resolve() / "outside.txt"
            outside.write_text("secret", encoding="utf-8")
            traversal = root / ".." / "outside.txt"
            self.assertIsNone(check_arch_docs._containing_root(traversal, root))
            with self.assertRaises(OSError):
                check_arch_docs._open_file_nofollow(traversal, root=root, disallow_symlink=True)
            # Simulate Windows fallback (O_NOFOLLOW == 0) with intermediate symlink.
            if hasattr(os, "symlink"):
                sub = Path(td).resolve() / "extdir"
                sub.mkdir()
                (sub / "f.txt").write_text("x", encoding="utf-8")
                link_dir = root / "linkdir"
                try:
                    os.symlink(sub, link_dir, target_is_directory=True)
                except (OSError, NotImplementedError):
                    pass
                else:
                    with mock.patch.object(check_arch_docs.os, "O_NOFOLLOW", 0, create=True):
                        with self.assertRaises(OSError):
                            check_arch_docs._open_file_nofollow(
                                link_dir / "f.txt", root=root, disallow_symlink=True
                            )

    def test_jp2_strict_structure_and_direct_ico_icns_acpi_checks(self) -> None:
        jp2_sig = b"\x00\x00\x00\x0cjP  \r\n\x87\n"
        # Fake empty boxes must be rejected
        fake_jp2 = (
            jp2_sig
            + struct.pack(">I", 8) + b"ftyp"
            + struct.pack(">I", 8) + b"jp2h"
            + struct.pack(">I", 0) + b"jp2c"
            + b"\x00" * 64
        )
        self.assertFalse(check_arch_docs._is_valid_jp2_structure(fake_jp2))

        # Valid minimal JP2 box structure
        ftyp = struct.pack(">I", 20) + b"ftyp" + b"jp2 " + struct.pack(">I", 0) + b"jp2 "
        ihdr = struct.pack(">I", 22) + b"ihdr" + struct.pack(">IIHBBBB", 16, 16, 3, 7, 7, 0, 0)
        jp2h = struct.pack(">I", 8 + len(ihdr)) + b"jp2h" + ihdr
        codestream = _jp2_codestream()
        jp2c = struct.pack(">I", 8 + len(codestream)) + b"jp2c" + codestream
        valid_jp2 = jp2_sig + ftyp + jp2h + jp2c
        self.assertTrue(check_arch_docs._is_valid_jp2_structure(valid_jp2))

        # Unknown box type appended to valid JP2 must be rejected
        smuggled_jp2 = valid_jp2 + struct.pack(">I", 12) + b"DUMP" + b"ABCD"
        self.assertFalse(check_arch_docs._is_valid_jp2_structure(smuggled_jp2))

        # Direct _is_valid_ico_structure(..., check_acpi=True) catches ACPI table inside DIB entry
        dib_pixels = bytearray(4 * 4 * 4)  # 4x4 32bpp XOR
        acpi_hdr = bytearray(36)
        acpi_hdr[0:4] = b"DSDT"
        acpi_hdr[4:8] = struct.pack("<I", 36)
        acpi_hdr[8] = 2
        acpi_hdr[10:16] = b"OEMID "
        acpi_hdr[16:24] = b"OEMTBLID"
        acpi_hdr[9] = (-sum(acpi_hdr)) & 0xFF
        dib_pixels[0:36] = acpi_hdr
        dib = struct.pack("<IIIHHIIIIII", 40, 4, 8, 1, 32, 0, len(dib_pixels), 0, 0, 0, 0) + bytes(dib_pixels)
        ico = struct.pack("<HHH", 0, 1, 1) + struct.pack("<BBBBHHII", 4, 4, 0, 0, 1, 32, len(dib), 22) + dib
        self.assertTrue(check_arch_docs._is_valid_ico_structure(ico, check_acpi=False))
        self.assertFalse(check_arch_docs._is_valid_ico_structure(ico, check_acpi=True))

        # Direct _is_valid_icns_structure(..., check_acpi=True) catches ACPI table inside JP2 entry
        codestream_acpi = _jp2_codestream(bytes(acpi_hdr))
        jp2c_acpi = struct.pack(">I", 8 + len(codestream_acpi)) + b"jp2c" + codestream_acpi
        jp2_acpi = jp2_sig + ftyp + jp2h + jp2c_acpi
        ic08 = b"ic08" + struct.pack(">I", 8 + len(jp2_acpi)) + jp2_acpi
        icns = b"icns" + struct.pack(">I", 8 + len(ic08)) + ic08
        self.assertTrue(check_arch_docs._is_valid_icns_structure(icns, check_acpi=False))
        self.assertFalse(check_arch_docs._is_valid_icns_structure(icns, check_acpi=True))


    def test_missing_dbus_interface_file_returns_error_not_exception(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            copy_root = Path(tmp) / "repo"
            _copy_minimal_repo_fixture(copy_root)
            (copy_root / "crates/ucc-dbus/src/interface.rs").unlink()
            errors = check_arch_docs.check_repo_consistency(copy_root, mode="design")
            self.assertTrue(
                any("crates/ucc-dbus/src/interface.rs" in e for e in errors),
                f"Expected missing D-Bus interface error, got: {errors}",
            )

    def test_r6_hardening_icns_jp2_png_webp_and_direct_acpi_checks(self) -> None:
        # 1. ICNS: duplicate it32 OSType rejected; icnV requires payload_len == 4; 8-bit masks require exact size
        it32_elem = b"it32" + struct.pack(">I", 12) + b"\x01\x02\x03\x04"
        dup_it32_icns = b"icns" + struct.pack(">I", 8 + 2 * len(it32_elem)) + it32_elem + it32_elem
        self.assertFalse(check_arch_docs._is_valid_icns_structure(dup_it32_icns))

        bad_icnv_elem = b"icnV" + struct.pack(">I", 10) + b"\x00\x01"
        bad_icnv_icns = b"icns" + struct.pack(">I", 8 + len(bad_icnv_elem)) + bad_icnv_elem
        self.assertFalse(check_arch_docs._is_valid_icns_structure(bad_icnv_icns))

        valid_it32_elem = b"it32" + struct.pack(">I", 8 + 8) + b"\x00\x00\x00\x00\x01\x02\x03\x04"

        good_icnv_elem = b"icnV" + struct.pack(">I", 12) + b"\x00\x00\x00\x01"
        icnv_only_icns = b"icns" + struct.pack(">I", 8 + len(good_icnv_elem)) + good_icnv_elem
        self.assertFalse(check_arch_docs._is_valid_icns_structure(icnv_only_icns))
        good_icnv_icns = (
            b"icns" + struct.pack(">I", 8 + len(good_icnv_elem) + len(valid_it32_elem)) + good_icnv_elem + valid_it32_elem
        )
        self.assertTrue(check_arch_docs._is_valid_icns_structure(good_icnv_icns))

        oversized_t8mk_elem = b"t8mk" + struct.pack(">I", 8 + 16385) + (b"\xff" * 16385)
        oversized_t8mk_icns = b"icns" + struct.pack(">I", 8 + len(oversized_t8mk_elem)) + oversized_t8mk_elem
        self.assertFalse(check_arch_docs._is_valid_icns_structure(oversized_t8mk_icns))

        exact_t8mk_elem = b"t8mk" + struct.pack(">I", 8 + 16384) + (b"\xff" * 16384)
        t8mk_only_icns = b"icns" + struct.pack(">I", 8 + len(exact_t8mk_elem)) + exact_t8mk_elem
        self.assertFalse(check_arch_docs._is_valid_icns_structure(t8mk_only_icns))
        t8mk_icnv_only_icns = (
            b"icns" + struct.pack(">I", 8 + len(exact_t8mk_elem) + len(good_icnv_elem)) + exact_t8mk_elem + good_icnv_elem
        )
        self.assertFalse(check_arch_docs._is_valid_icns_structure(t8mk_icnv_only_icns))
        exact_t8mk_icns = (
            b"icns" + struct.pack(">I", 8 + len(exact_t8mk_elem) + len(valid_it32_elem)) + exact_t8mk_elem + valid_it32_elem
        )
        self.assertTrue(check_arch_docs._is_valid_icns_structure(exact_t8mk_icns))

        # 2. JP2: jp2h subbox allowlist, no duplicate ihdr, jP only at offset==0 & box_len==12, direct check_acpi
        jp2_sig = b"\x00\x00\x00\x0cjP  \r\n\x87\n"
        ftyp = struct.pack(">I", 20) + b"ftyp" + b"jp2 " + struct.pack(">I", 0) + b"jp2 "
        ihdr = struct.pack(">I", 22) + b"ihdr" + struct.pack(">IIHBBBB", 16, 16, 3, 7, 7, 0, 0)
        colr = struct.pack(">I", 15) + b"colr" + b"\x01\x00\x00\x00\x00\x00\x10"
        codestream = _jp2_codestream()
        jp2c = struct.pack(">I", 8 + len(codestream)) + b"jp2c" + codestream

        jp2h_with_colr = struct.pack(">I", 8 + len(ihdr) + len(colr)) + b"jp2h" + ihdr + colr
        self.assertTrue(check_arch_docs._is_valid_jp2_structure(jp2_sig + ftyp + jp2h_with_colr + jp2c))

        bad_sub = struct.pack(">I", 12) + b"DUMP" + b"ABCD"
        jp2h_bad_sub = struct.pack(">I", 8 + len(ihdr) + len(bad_sub)) + b"jp2h" + ihdr + bad_sub
        self.assertFalse(check_arch_docs._is_valid_jp2_structure(jp2_sig + ftyp + jp2h_bad_sub + jp2c))

        jp2h_dup_ihdr = struct.pack(">I", 8 + 2 * len(ihdr)) + b"jp2h" + ihdr + ihdr
        self.assertFalse(check_arch_docs._is_valid_jp2_structure(jp2_sig + ftyp + jp2h_dup_ihdr + jp2c))

        jp2h_ok = struct.pack(">I", 8 + len(ihdr)) + b"jp2h" + ihdr
        second_jp_sig = struct.pack(">I", 12) + b"jP  " + b"\r\n\x87\n"
        self.assertFalse(check_arch_docs._is_valid_jp2_structure(jp2_sig + ftyp + jp2h_ok + second_jp_sig + jp2c))

        acpi_hdr = b"DSDT" + struct.pack("<I", 36) + b"\x00" * 28
        cs_acpi = _jp2_codestream(acpi_hdr)
        jp2c_acpi = struct.pack(">I", 8 + len(cs_acpi)) + b"jp2c" + cs_acpi
        jp2_with_acpi = jp2_sig + ftyp + jp2h_ok + jp2c_acpi
        self.assertTrue(check_arch_docs._is_valid_jp2_structure(jp2_with_acpi, check_acpi=False))
        self.assertFalse(check_arch_docs._is_valid_jp2_structure(jp2_with_acpi, check_acpi=True))

        # 3. PNG: duplicate IHDR chunk rejected
        png_ihdr = struct.pack(">IIBBBBB", 1, 1, 8, 2, 0, 0, 0)
        dup_ihdr_png = (
            b"\x89PNG\r\n\x1a\n"
            + _png_chunk(b"IHDR", png_ihdr)
            + _png_chunk(b"IHDR", png_ihdr)
            + _png_chunk(b"IDAT", zlib.compress(b"\x00\x10\x20\x30"))
            + _png_chunk(b"IEND", b"")
        )
        self.assertFalse(check_arch_docs._is_valid_png_structure(dup_ihdr_png))

        # 4. WebP: ANIM chunk requires chunk_size == 6; animated ANMF (ALPH + odd VP8L / even VP8 ); direct check_acpi
        vp8_payload = b"\x10\x00\x00\x9d\x01\x2a\x01\x00\x01\x00"
        bad_anim_body = b"WEBP" + b"ANIM" + struct.pack("<I", 8) + b"\x00" * 8 + b"VP8 " + struct.pack("<I", len(vp8_payload)) + vp8_payload
        self.assertFalse(
            check_arch_docs._is_valid_webp_structure(b"RIFF" + struct.pack("<I", len(bad_anim_body)) + bad_anim_body)
        )
        good_anim_body = b"WEBP" + b"ANIM" + struct.pack("<I", 6) + b"\x00" * 6 + b"VP8 " + struct.pack("<I", len(vp8_payload)) + vp8_payload
        self.assertTrue(
            check_arch_docs._is_valid_webp_structure(b"RIFF" + struct.pack("<I", len(good_anim_body)) + good_anim_body)
        )

        vp8x_chunk = b"VP8X" + struct.pack("<I", 10) + b"\x12\x00\x00\x00\x00\x00\x00\x00\x00\x00"
        anim_chunk = b"ANIM" + struct.pack("<I", 6) + b"\x00" * 6
        alph_sub = b"ALPH" + struct.pack("<I", 2) + b"\x00\xff"
        odd_vp8l_payload = b"\x2f\x00\x00\x00\x00"  # 5 bytes (odd), last sub-chunk in ANMF without trailing pad
        odd_vp8l_sub = b"VP8L" + struct.pack("<I", len(odd_vp8l_payload)) + odd_vp8l_payload
        anmf_odd_payload = (b"\x00" * 16) + alph_sub + odd_vp8l_sub
        anmf_odd_chunk = b"ANMF" + struct.pack("<I", len(anmf_odd_payload)) + anmf_odd_payload + b"\x00"
        even_vp8_sub = b"VP8 " + struct.pack("<I", len(vp8_payload)) + vp8_payload
        anmf_even_payload = (b"\x00" * 16) + even_vp8_sub
        anmf_even_chunk = b"ANMF" + struct.pack("<I", len(anmf_even_payload)) + anmf_even_payload
        animated_webp_body = b"WEBP" + vp8x_chunk + anim_chunk + anmf_odd_chunk + anmf_even_chunk
        animated_webp = b"RIFF" + struct.pack("<I", len(animated_webp_body)) + animated_webp_body
        self.assertTrue(check_arch_docs._is_valid_webp_structure(animated_webp))

        webp_acpi_body = b"WEBP" + b"VP8 " + struct.pack("<I", len(vp8_payload)) + vp8_payload + b"EXIF" + struct.pack("<I", len(acpi_hdr)) + acpi_hdr
        webp_acpi = b"RIFF" + struct.pack("<I", len(webp_acpi_body)) + webp_acpi_body
        self.assertTrue(check_arch_docs._is_valid_webp_structure(webp_acpi, check_acpi=False))
        self.assertFalse(check_arch_docs._is_valid_webp_structure(webp_acpi, check_acpi=True))

        jpg_acpi = (
            b"\xff\xd8"
            + b"\xff\xfe" + struct.pack(">H", 2 + len(acpi_hdr)) + acpi_hdr
            + _jpeg_sof0()
            + _jpeg_sos()
            + b"\x11\x22"
            + b"\xff\xd9"
        )
        self.assertTrue(check_arch_docs._is_valid_jpeg_structure(jpg_acpi, check_acpi=False))
        self.assertFalse(check_arch_docs._is_valid_jpeg_structure(jpg_acpi, check_acpi=True))

    def test_r10_pqc_offline_fallback_diagnostics_and_symlink_skip(self) -> None:
        # 8a. Fallback cargo run includes --offline
        with tempfile.TemporaryDirectory(prefix="ucc-pqc-offline-") as td:
            fake_repo = Path(td)
            manifest = fake_repo / "tools" / "Cargo.toml"
            manifest.parent.mkdir(parents=True, exist_ok=True)
            manifest.write_text("[workspace]\n", encoding="utf-8")
            with mock.patch.dict(os.environ, {}, clear=False):
                os.environ.pop("UCC_E6_VERIFY_BIN", None)
                cmd = check_arch_docs._resolve_pqc_verifier_cmd(fake_repo, None)
            self.assertIsNotNone(cmd)
            self.assertIn("--offline", cmd)
            self.assertIn("--locked", cmd)

        # 8b. TimeoutExpired and OSError produce diagnostic messages instead of silent False
        fake_ed_pk = "00" * 32
        fake_ml_pk = "11" * 2592
        fake_ed_sig = "22" * 64
        fake_ml_sig = "33" * 4627
        with mock.patch.object(check_arch_docs, "_resolve_pqc_verifier_cmd", return_value=["ucc-e6-verify"]):
            with mock.patch.object(
                check_arch_docs.subprocess,
                "run",
                side_effect=subprocess.TimeoutExpired(cmd=["ucc-e6-verify"], timeout=60),
            ):
                ok, err = check_arch_docs._verify_hybrid_pqc_signature_detailed(
                    fake_ed_pk, fake_ml_pk, b"payload", fake_ed_sig, fake_ml_sig
                )
            self.assertFalse(ok)
            self.assertIsNotNone(err)
            self.assertIn("timed out", err)

            with mock.patch.object(
                check_arch_docs.subprocess,
                "run",
                side_effect=OSError("exec format error"),
            ):
                ok2, err2 = check_arch_docs._verify_hybrid_pqc_signature_detailed(
                    fake_ed_pk, fake_ml_pk, b"payload", fake_ed_sig, fake_ml_sig
                )
            self.assertFalse(ok2)
            self.assertIsNotNone(err2)
            self.assertIn("exec format error", err2)

        # 9. Symlinks skipped by check_firmware_leak_guard
        if os.name != "nt":
            with tempfile.TemporaryDirectory(prefix="ucc-symlink-") as td:
                outside = Path(td) / "outside_secret.txt"
                outside.write_bytes(b"Definition" + b'Block ("dsdt.aml", "DSDT", 2, "OEM", "LEAK", 1) {}\n')
                repo = Path(td) / "repo"
                repo.mkdir()
                link = repo / "docs" / "link.txt"
                link.parent.mkdir(parents=True)
                link.symlink_to(outside)
                errors = check_arch_docs.check_firmware_leak_guard(repo, tracked_files=["docs/link.txt"])
                self.assertEqual(errors, [])


    def test_r6_round3_fixes(self) -> None:
        # 1. (P0) JP2 with `free` box inside .icns must be rejected
        jp2_sig = b"\x00\x00\x00\x0cjP  \r\n\x87\n"
        ftyp = struct.pack(">I", 20) + b"ftyp" + b"jp2 " + struct.pack(">I", 0) + b"jp2 "
        ihdr = struct.pack(">I", 22) + b"ihdr" + struct.pack(">IIHBBBB", 16, 16, 3, 7, 7, 0, 0)
        jp2h = struct.pack(">I", 8 + len(ihdr)) + b"jp2h" + ihdr
        codestream = _jp2_codestream()
        jp2c = struct.pack(">I", 8 + len(codestream)) + b"jp2c" + codestream
        free_box = struct.pack(">I", 8 + 16) + b"free" + (b"A" * 16)
        jp2_with_free = jp2_sig + ftyp + jp2h + free_box + jp2c
        self.assertFalse(check_arch_docs._is_valid_jp2_structure(jp2_with_free))
        ic08_free = b"ic08" + struct.pack(">I", 8 + len(jp2_with_free)) + jp2_with_free
        icns_free = b"icns" + struct.pack(">I", 8 + len(ic08_free)) + ic08_free
        self.assertFalse(check_arch_docs._is_valid_icns_structure(icns_free))

        # 2. (P1) ICNS: it32 zero-prefix, TOC % 8 == 0, legacy+mask < 64 KiB (single 64 KiB it32 rejected)
        bad_prefix_it32 = b"it32" + struct.pack(">I", 8 + 8) + b"\x00\x00\x00\x01\xaa\xbb\xcc\xdd"
        self.assertFalse(
            check_arch_docs._is_valid_icns_structure(
                b"icns" + struct.pack(">I", 8 + len(bad_prefix_it32)) + bad_prefix_it32
            )
        )
        full_64k_it32 = b"it32" + struct.pack(">I", 8 + 65536) + (b"\x00\x00\x00\x00" + b"\xaa" * 65532)
        self.assertFalse(
            check_arch_docs._is_valid_icns_structure(
                b"icns" + struct.pack(">I", 8 + len(full_64k_it32)) + full_64k_it32
            )
        )
        valid_it32 = b"it32" + struct.pack(">I", 8 + 8) + b"\x00\x00\x00\x00\x11\x22\x33\x44"
        bad_toc = b"TOC " + struct.pack(">I", 8 + 10) + (b"\x00" * 10)
        self.assertFalse(
            check_arch_docs._is_valid_icns_structure(
                b"icns" + struct.pack(">I", 8 + len(bad_toc) + len(valid_it32)) + bad_toc + valid_it32
            )
        )
        good_toc = b"TOC " + struct.pack(">I", 8 + 8) + b"it32" + struct.pack(">I", 16)
        self.assertTrue(
            check_arch_docs._is_valid_icns_structure(
                b"icns" + struct.pack(">I", 8 + len(good_toc) + len(valid_it32)) + good_toc + valid_it32
            )
        )

        # 3. (P1) JP2 jp2h subbox with sub_len == 0 (extends to end of jp2h)
        colr_zero_len = struct.pack(">I", 0) + b"colr" + b"\x01\x00\x00\x00\x00\x00\x10"
        jp2h_zero_sub = struct.pack(">I", 8 + len(ihdr) + len(colr_zero_len)) + b"jp2h" + ihdr + colr_zero_len
        self.assertTrue(check_arch_docs._is_valid_jp2_structure(jp2_sig + ftyp + jp2h_zero_sub + jp2c))

        # 4. (P2) check_release_evidence_gate rejects unsupported requirement release instead of skipping
        bad_rel_toml = {
            "requirement": [
                {
                    "id": "M16.BADREL",
                    "release": "9.9.9",
                    "status": "verified",
                    "evidence_status": "verified",
                }
            ]
        }
        errs_bad_rel = check_arch_docs.check_release_evidence_gate(bad_rel_toml, "1.2.0")
        self.assertTrue(
            any("BLOCKED [1.2.0] `M16.BADREL`: unsupported release `9.9.9`." in e for e in errs_bad_rel),
            errs_bad_rel,
        )

        # 6. (P2) git subprocess calls pass timeout=30 and handle TimeoutExpired gracefully
        with mock.patch.object(
            check_arch_docs.subprocess,
            "run",
            side_effect=subprocess.TimeoutExpired(cmd=["git"], timeout=30),
        ):
            self.assertFalse(check_arch_docs._verify_git_head_revision(Path("."), "a" * 40, {}))
            with tempfile.TemporaryDirectory() as td:
                (Path(td) / "ok.txt").write_text("hi\n", encoding="utf-8")
                self.assertEqual(check_arch_docs._list_tracked_files(Path(td)), ["ok.txt"])

        # 7. (P3) PNG width/height > 0 & IDAT length > 0; JPEG SOF before SOS & strict 0xFF 0x00 stuffing
        zero_dim_png = (
            b"\x89PNG\r\n\x1a\n"
            + _png_chunk(b"IHDR", struct.pack(">IIBBBBB", 0, 1, 8, 2, 0, 0, 0))
            + _png_chunk(b"IDAT", zlib.compress(b"\x00\x10\x20\x30"))
            + _png_chunk(b"IEND", b"")
        )
        self.assertFalse(check_arch_docs._is_valid_png_structure(zero_dim_png))
        empty_idat_png = (
            b"\x89PNG\r\n\x1a\n"
            + _png_chunk(b"IHDR", struct.pack(">IIBBBBB", 1, 1, 8, 2, 0, 0, 0))
            + _png_chunk(b"IDAT", b"")
            + _png_chunk(b"IEND", b"")
        )
        self.assertFalse(check_arch_docs._is_valid_png_structure(empty_idat_png))

        sos_before_sof_jpg = (
            b"\xff\xd8"
            + _jpeg_sos() + b"\x11\x22"
            + _jpeg_sof0()
            + b"\xff\xd9"
        )
        self.assertFalse(check_arch_docs._is_valid_jpeg_structure(sos_before_sof_jpg))
        bad_stuffing_jpg = (
            b"\xff\xd8"
            + _jpeg_sof0()
            + _jpeg_sos()
            + b"\x11\xff\xff\x00\x22"
            + b"\xff\xd9"
        )
        self.assertFalse(check_arch_docs._is_valid_jpeg_structure(bad_stuffing_jpg))

        # 8. (P3) check_dod_arithmetic accumulates errors without early return; unused helper removed
        dod_errs = check_arch_docs.check_dod_arithmetic(f"{check_arch_docs.FORBIDDEN_CONTRADICTION_PHRASES[0]} without heading")
        self.assertTrue(any("Missing §5.1 DoD total count" in e for e in dod_errs), dod_errs)
        self.assertTrue(any("Missing §5.1 body" in e for e in dod_errs), dod_errs)
        self.assertTrue(any("Forbidden contradictory phrase" in e for e in dod_errs), dod_errs)
        self.assertTrue(any("BLOCKED" in e for e in dod_errs), dod_errs)
        self.assertFalse(hasattr(check_arch_docs, "check_doc_gate_references"))

        # 9. (P3) check_firmware_leak_guard normalizes paths and rejects .. / leading /
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            errs_paths = check_arch_docs.check_firmware_leak_guard(
                repo, tracked_files=["../escape.bin", "/abs/path.bin"]
            )
            self.assertEqual(len(errs_paths), 2, errs_paths)
            self.assertTrue(all("outside repository root" in e for e in errs_paths), errs_paths)


    def test_r6_round4_image_smuggling_and_structure_hardening(self) -> None:
        # 1. PNG: fixed chunk sizes, >=64 KiB metadata smuggling, IHDR[8:13], IDAT zlib/size check
        ihdr_1x1 = struct.pack(">IIBBBBB", 1, 1, 8, 2, 0, 0, 0)
        idat_1x1 = zlib.compress(b"\x00\x10\x20\x30")

        # Valid gAMA (4 bytes) passes; wrong gAMA size (5 bytes) fails
        png_good_gama = (
            b"\x89PNG\r\n\x1a\n"
            + _png_chunk(b"IHDR", ihdr_1x1)
            + _png_chunk(b"gAMA", struct.pack(">I", 45455))
            + _png_chunk(b"IDAT", idat_1x1)
            + _png_chunk(b"IEND", b"")
        )
        self.assertTrue(check_arch_docs._is_valid_png_structure(png_good_gama))

        png_bad_gama = (
            b"\x89PNG\r\n\x1a\n"
            + _png_chunk(b"IHDR", ihdr_1x1)
            + _png_chunk(b"gAMA", b"\x00" * 5)
            + _png_chunk(b"IDAT", idat_1x1)
            + _png_chunk(b"IEND", b"")
        )
        self.assertFalse(check_arch_docs._is_valid_png_structure(png_bad_gama))

        # >= 64 KiB smuggled across tEXt chunks rejected
        png_meta_smuggle = (
            b"\x89PNG\r\n\x1a\n"
            + _png_chunk(b"IHDR", ihdr_1x1)
            + _png_chunk(b"tEXt", b"k\x00" + b"A" * (32 * 1024))
            + _png_chunk(b"tEXt", b"k\x00" + b"B" * (32 * 1024))
            + _png_chunk(b"IDAT", idat_1x1)
            + _png_chunk(b"IEND", b"")
        )
        self.assertFalse(check_arch_docs._is_valid_png_structure(png_meta_smuggle))

        # Invalid IHDR[8:13] (e.g. bad bit_depth=4 for RGB color_type=2, bad compression=1, bad interlace=2)
        for bad_ihdr in (
            struct.pack(">IIBBBBB", 1, 1, 4, 2, 0, 0, 0),
            struct.pack(">IIBBBBB", 1, 1, 8, 2, 1, 0, 0),
            struct.pack(">IIBBBBB", 1, 1, 8, 2, 0, 1, 0),
            struct.pack(">IIBBBBB", 1, 1, 8, 2, 0, 0, 2),
        ):
            bad_png = (
                b"\x89PNG\r\n\x1a\n"
                + _png_chunk(b"IHDR", bad_ihdr)
                + _png_chunk(b"IDAT", idat_1x1)
                + _png_chunk(b"IEND", b"")
            )
            self.assertFalse(check_arch_docs._is_valid_png_structure(bad_png))

        # Corrupted IDAT, mismatched decompressed size, and trailing bytes after zlib stream rejected
        for bad_idat in (
            b"not-valid-zlib-data",
            zlib.compress(b"\x00\x10\x20\x30\x40"),  # 5 bytes != expected 4
            idat_1x1 + b"smuggled-trailing-bytes",
        ):
            bad_png = (
                b"\x89PNG\r\n\x1a\n"
                + _png_chunk(b"IHDR", ihdr_1x1)
                + _png_chunk(b"IDAT", bad_idat)
                + _png_chunk(b"IEND", b"")
            )
            self.assertFalse(check_arch_docs._is_valid_png_structure(bad_png))

        # 2. WebP: >=64 KiB metadata smuggling, ALPH size bounds, VP8 zero width/height
        vp8_ok = b"\x10\x00\x00\x9d\x01\x2a\x01\x00\x01\x00"
        webp_meta_body = (
            b"WEBP"
            + b"VP8 " + struct.pack("<I", len(vp8_ok)) + vp8_ok
            + b"EXIF" + struct.pack("<I", 32 * 1024) + (b"E" * (32 * 1024))
            + b"XMP " + struct.pack("<I", 32 * 1024) + (b"X" * (32 * 1024))
        )
        self.assertFalse(
            check_arch_docs._is_valid_webp_structure(
                b"RIFF" + struct.pack("<I", len(webp_meta_body)) + webp_meta_body
            )
        )
        for bad_alph_len in (0, 64 * 1024):
            alph_body = (
                b"WEBP"
                + b"ALPH" + struct.pack("<I", bad_alph_len) + (b"\x00" * bad_alph_len)
                + b"VP8 " + struct.pack("<I", len(vp8_ok)) + vp8_ok
            )
            self.assertFalse(
                check_arch_docs._is_valid_webp_structure(
                    b"RIFF" + struct.pack("<I", len(alph_body)) + alph_body
                )
            )
        for bad_vp8 in (
            b"\x10\x00\x00\x9d\x01\x2a\x00\x00\x01\x00",  # width=0
            b"\x10\x00\x00\x9d\x01\x2a\x01\x00\x00\x00",  # height=0
        ):
            bad_vp8_body = b"WEBP" + b"VP8 " + struct.pack("<I", len(bad_vp8)) + bad_vp8
            self.assertFalse(
                check_arch_docs._is_valid_webp_structure(
                    b"RIFF" + struct.pack("<I", len(bad_vp8_body)) + bad_vp8_body
                )
            )

        # 3. JPEG: marker allowlist, >=64 KiB APPn/COM smuggling, SOF0 length & non-zero dimensions
        jpg_bad_marker = (
            b"\xff\xd8"
            + b"\xff\xc8" + struct.pack(">H", 4) + b"\x00\x01"  # JPG reserved marker not in allowlist
            + _jpeg_sof0()
            + _jpeg_sos() + b"\x11\x22"
            + b"\xff\xd9"
        )
        self.assertFalse(check_arch_docs._is_valid_jpeg_structure(jpg_bad_marker))

        jpg_meta_smuggle = (
            b"\xff\xd8"
            + b"\xff\xe1" + struct.pack(">H", 32770) + (b"A" * 32768)
            + b"\xff\xfe" + struct.pack(">H", 32770) + (b"B" * 32768)
            + _jpeg_sof0()
            + _jpeg_sos() + b"\x11\x22"
            + b"\xff\xd9"
        )
        self.assertFalse(check_arch_docs._is_valid_jpeg_structure(jpg_meta_smuggle))

        for bad_sof in (
            b"\xff\xc0" + struct.pack(">H", 4) + b"\x00\x01",  # seg_len < 8
            _jpeg_sof0(height=0, width=1),
            _jpeg_sof0(height=1, width=0),
        ):
            bad_jpg = (
                b"\xff\xd8"
                + bad_sof
                + _jpeg_sos() + b"\x11\x22"
                + b"\xff\xd9"
            )
            self.assertFalse(check_arch_docs._is_valid_jpeg_structure(bad_jpg))

        # 4. JP2: no duplicate ftyp/jp2h, ftyp at offset==12 & <=256, jp2h non-ihdr < 64 KiB & unique colr/cdef/bpcc, SIZ check
        jp2_sig = b"\x00\x00\x00\x0cjP  \r\n\x87\n"
        ftyp = struct.pack(">I", 20) + b"ftyp" + b"jp2 " + struct.pack(">I", 0) + b"jp2 "
        ihdr = struct.pack(">I", 22) + b"ihdr" + struct.pack(">IIHBBBB", 16, 16, 3, 7, 7, 0, 0)
        jp2h = struct.pack(">I", 8 + len(ihdr)) + b"jp2h" + ihdr
        cs = _jp2_codestream()
        jp2c = struct.pack(">I", 8 + len(cs)) + b"jp2c" + cs

        # Duplicate ftyp / duplicate jp2h / ftyp not at offset 12 / oversized ftyp (>256)
        self.assertFalse(check_arch_docs._is_valid_jp2_structure(jp2_sig + ftyp + ftyp + jp2h + jp2c))
        self.assertFalse(check_arch_docs._is_valid_jp2_structure(jp2_sig + ftyp + jp2h + jp2h + jp2c))
        self.assertFalse(check_arch_docs._is_valid_jp2_structure(jp2_sig + jp2h + ftyp + jp2c))
        big_ftyp = struct.pack(">I", 8 + 260) + b"ftyp" + b"jp2 " + struct.pack(">I", 0) + (b"jp2 " * 63)
        self.assertFalse(check_arch_docs._is_valid_jp2_structure(jp2_sig + big_ftyp + jp2h + jp2c))

        # Duplicate colr inside jp2h & >= 64 KiB non-ihdr subbox smuggling inside jp2h
        colr = struct.pack(">I", 15) + b"colr" + b"\x01\x00\x00\x00\x00\x00\x10"
        jp2h_dup_colr = struct.pack(">I", 8 + len(ihdr) + 2 * len(colr)) + b"jp2h" + ihdr + colr + colr
        self.assertFalse(check_arch_docs._is_valid_jp2_structure(jp2_sig + ftyp + jp2h_dup_colr + jp2c))

        big_res = struct.pack(">I", 8 + 64 * 1024) + b"res " + (b"\x00" * (64 * 1024))
        jp2h_smuggle = struct.pack(">I", 8 + len(ihdr) + len(big_res)) + b"jp2h" + ihdr + big_res
        self.assertFalse(check_arch_docs._is_valid_jp2_structure(jp2_sig + ftyp + jp2h_smuggle + jp2c))

        # Invalid SIZ header (L_siz < 41 or Xsiz == 0 or Ysiz == 0)
        for bad_cs in (
            b"\xff\x4f\xff\x51" + struct.pack(">H", 30) + (b"\x00" * 38) + b"\xff\xd9",
            _jp2_codestream(xsiz=0, ysiz=16),
            _jp2_codestream(xsiz=16, ysiz=0),
        ):
            bad_jp2c = struct.pack(">I", 8 + len(bad_cs)) + b"jp2c" + bad_cs
            self.assertFalse(check_arch_docs._is_valid_jp2_structure(jp2_sig + ftyp + jp2h + bad_jp2c))

    def test_r6_round4_git_env_isolation_dbus_error_digit_boundary_and_v2_gate(self) -> None:
        # 1. target_release="2.0.0" enforces both 1.2.0 and 2.0.0 requirements
        data = self._load_live_toml()
        errs_v2 = check_arch_docs.check_release_evidence_gate(data, "2.0.0", repo_root=REPO_ROOT)
        self.assertTrue(any("BLOCKED [2.0.0]" in e and "V2.THERMAL.PID" in e for e in errs_v2), errs_v2[:5])
        self.assertTrue(any("BLOCKED [2.0.0]" in e and "STAND.MODE-C" in e for e in errs_v2), errs_v2[:5])

        # 2. ValueError from badge_stats.parse_dbus_interface produces diagnostic error, not exception
        with tempfile.TemporaryDirectory() as tmp:
            copy_root = Path(tmp) / "repo"
            _copy_minimal_repo_fixture(copy_root)
            (copy_root / "crates/ucc-dbus/src/interface.rs").write_text("// malformed dbus\n", encoding="utf-8")
            errors = check_arch_docs.check_repo_consistency(copy_root, mode="design")
            self.assertTrue(
                any("Failed to parse crates/ucc-dbus/src/interface.rs" in e for e in errors),
                f"Expected parse_dbus_interface error, got: {errors}",
            )

        # 3. Digit boundary (?<!\d) rejects "110 манифестов" when live count is 10
        with tempfile.TemporaryDirectory() as tmp:
            copy_root = Path(tmp) / "repo"
            _copy_minimal_repo_fixture(copy_root)
            plan_path = copy_root / check_arch_docs.PLAN_REL
            plan_text = plan_path.read_text(encoding="utf-8")
            plan_text = plan_text.replace("10 версионируемых манифестов", "110 версионируемых манифестов")
            plan_text = plan_text.replace("10 манифестов", "110 манифестов")
            plan_path.write_text(plan_text, encoding="utf-8")
            errors = check_arch_docs.check_repo_consistency(copy_root, mode="design")
            self.assertTrue(
                any("Master Plan missing `10 манифестов` reference" in e for e in errors),
                f"Expected digit-boundary manifest parity error, got: {errors}",
            )

        # 4. Parenthetical before RHS state in transition line is stripped before TRANSITION_RHS_CHECK_RE
        variants = {"NotStarted", "Dispatched", "ConfirmedApplied"}
        paren_bad = "- NotStarted → (after ACK) UndeclaredAfterParen\n"
        errs_paren = check_arch_docs.check_transition_closure(paren_bad, variants)
        self.assertTrue(any("UndeclaredAfterParen" in e for e in errs_paren), errs_paren)

        # 5. GIT_DIR override in environment does not hijack _verify_git_commit_ancestor or _list_tracked_files
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "git_iso"
            self._init_git_fixture(repo, {"src/ok.rs": b"fn main() {}\n"})
            clean_env = check_arch_docs._clean_git_env()
            subprocess.run(["git", "-C", str(repo), "config", "user.email", "t@example.com"], env=clean_env, check=True)
            subprocess.run(["git", "-C", str(repo), "config", "user.name", "T"], env=clean_env, check=True)
            subprocess.run(["git", "-C", str(repo), "commit", "-q", "-m", "init"], env=clean_env, check=True)
            head_sha = subprocess.check_output(
                ["git", "-C", str(repo), "rev-parse", "HEAD"], env=clean_env, text=True
            ).strip()

            with mock.patch.dict(os.environ, {"GIT_DIR": "/nonexistent/hijacked.git"}, clear=False):
                self.assertTrue(check_arch_docs._verify_git_head_revision(repo, head_sha, {}))
                self.assertEqual(check_arch_docs._list_tracked_files(repo), ["src/ok.rs"])


    def test_r6_round5_png_webp_jpeg_jp2_dotfile_cli_and_dod_hardening(self) -> None:
        ihdr_1x1 = struct.pack(">IIBBBBB", 1, 1, 8, 2, 0, 0, 0)
        idat_1x1 = zlib.compress(b"\x00\x10\x20\x30")

        def make_png_with(*chunks: tuple[bytes, bytes]) -> bytes:
            body = b"".join(_png_chunk(ct, pl) for ct, pl in chunks)
            return (
                b"\x89PNG\r\n\x1a\n"
                + _png_chunk(b"IHDR", ihdr_1x1)
                + body
                + _png_chunk(b"IDAT", idat_1x1)
                + _png_chunk(b"IEND", b"")
            )

        # 1. PNG: APNG chunks (acTL/fcTL/fdAT) rejected
        for apng_chunk in (
            (b"acTL", b"\x00" * 8),
            (b"fcTL", b"\x00" * 26),
            (b"fdAT", b"\x00" * 16),
        ):
            self.assertFalse(check_arch_docs._is_valid_png_structure(make_png_with(apng_chunk)))

        # PNG: PLTE, tRNS, sBIT, bKGD, hIST bounds and uniqueness
        self.assertTrue(check_arch_docs._is_valid_png_structure(make_png_with((b"PLTE", b"\x01\x02\x03"))))
        self.assertFalse(check_arch_docs._is_valid_png_structure(make_png_with((b"PLTE", b""))))
        self.assertFalse(check_arch_docs._is_valid_png_structure(make_png_with((b"PLTE", b"\x01\x02\x03\x04"))))
        self.assertFalse(check_arch_docs._is_valid_png_structure(make_png_with((b"PLTE", b"\x00" * 771))))
        self.assertFalse(
            check_arch_docs._is_valid_png_structure(
                make_png_with((b"PLTE", b"\x01\x02\x03"), (b"PLTE", b"\x04\x05\x06"))
            )
        )

        self.assertTrue(check_arch_docs._is_valid_png_structure(make_png_with((b"tRNS", b"\x80"))))
        self.assertFalse(check_arch_docs._is_valid_png_structure(make_png_with((b"tRNS", b""))))
        self.assertFalse(check_arch_docs._is_valid_png_structure(make_png_with((b"tRNS", b"\x00" * 257))))
        self.assertFalse(
            check_arch_docs._is_valid_png_structure(make_png_with((b"tRNS", b"\x80"), (b"tRNS", b"\x80")))
        )

        self.assertTrue(check_arch_docs._is_valid_png_structure(make_png_with((b"sBIT", b"\x08\x08\x08"))))
        self.assertFalse(check_arch_docs._is_valid_png_structure(make_png_with((b"sBIT", b""))))
        self.assertFalse(check_arch_docs._is_valid_png_structure(make_png_with((b"sBIT", b"\x08" * 5))))
        self.assertFalse(
            check_arch_docs._is_valid_png_structure(make_png_with((b"sBIT", b"\x08"), (b"sBIT", b"\x08")))
        )

        self.assertTrue(check_arch_docs._is_valid_png_structure(make_png_with((b"bKGD", b"\x00" * 6))))
        self.assertFalse(check_arch_docs._is_valid_png_structure(make_png_with((b"bKGD", b"\x00" * 3))))
        self.assertFalse(
            check_arch_docs._is_valid_png_structure(make_png_with((b"bKGD", b"\x00"), (b"bKGD", b"\x00")))
        )

        self.assertTrue(check_arch_docs._is_valid_png_structure(make_png_with((b"hIST", b"\x00\x01"))))
        self.assertFalse(check_arch_docs._is_valid_png_structure(make_png_with((b"hIST", b""))))
        self.assertFalse(check_arch_docs._is_valid_png_structure(make_png_with((b"hIST", b"\x00\x01\x02"))))
        self.assertFalse(check_arch_docs._is_valid_png_structure(make_png_with((b"hIST", b"\x00" * 514))))
        self.assertFalse(
            check_arch_docs._is_valid_png_structure(make_png_with((b"hIST", b"\x00\x01"), (b"hIST", b"\x00\x02")))
        )

        # PNG: duplicate fixed single-occurrence chunks rejected
        for fixed_ct, fixed_len in check_arch_docs.PNG_FIXED_CHUNK_SIZES.items():
            dup_png = make_png_with((fixed_ct, b"\x00" * fixed_len), (fixed_ct, b"\x00" * fixed_len))
            self.assertFalse(check_arch_docs._is_valid_png_structure(dup_png), f"Duplicate {fixed_ct!r} must fail")

        # 2. WebP: cumulative ALPH >= 64 KiB across ANMF frames, duplicate VP8X/ANIM/ALPH, 2 ALPH in one ANMF
        vp8_ok = b"\x10\x00\x00\x9d\x01\x2a\x01\x00\x01\x00"
        vp8_chunk = b"VP8 " + struct.pack("<I", len(vp8_ok)) + vp8_ok
        vp8x_chunk = b"VP8X" + struct.pack("<I", 10) + (b"\x00" * 10)
        anim_chunk = b"ANIM" + struct.pack("<I", 6) + (b"\x00" * 6)

        def wrap_webp(body: bytes) -> bytes:
            return b"RIFF" + struct.pack("<I", len(body)) + body

        alph_32k = b"ALPH" + struct.pack("<I", 32 * 1024) + (b"\x00" * (32 * 1024))
        anmf_32k_payload = (b"\x00" * 16) + alph_32k + vp8_chunk
        anmf_32k = b"ANMF" + struct.pack("<I", len(anmf_32k_payload)) + anmf_32k_payload
        self.assertFalse(
            check_arch_docs._is_valid_webp_structure(
                wrap_webp(b"WEBP" + vp8x_chunk + anim_chunk + anmf_32k + anmf_32k)
            )
        )
        # Duplicate top-level VP8X, ANIM, ALPH
        self.assertFalse(check_arch_docs._is_valid_webp_structure(wrap_webp(b"WEBP" + vp8x_chunk + vp8x_chunk + vp8_chunk)))
        self.assertFalse(check_arch_docs._is_valid_webp_structure(wrap_webp(b"WEBP" + anim_chunk + anim_chunk + vp8_chunk)))
        small_alph = b"ALPH" + struct.pack("<I", 4) + b"\x00\x01\x02\x03"
        self.assertFalse(check_arch_docs._is_valid_webp_structure(wrap_webp(b"WEBP" + small_alph + small_alph + vp8_chunk)))
        # Two ALPH inside a single ANMF
        anmf_dup_alph_payload = (b"\x00" * 16) + small_alph + small_alph + vp8_chunk
        anmf_dup_alph = b"ANMF" + struct.pack("<I", len(anmf_dup_alph_payload)) + anmf_dup_alph_payload
        self.assertFalse(check_arch_docs._is_valid_webp_structure(wrap_webp(b"WEBP" + vp8x_chunk + anim_chunk + anmf_dup_alph)))

        # 3. JPEG: cumulative DQT/DHT >= 64 KiB, DRI/DNL seg_len != 4, duplicate SOF, bad SOF Nf/len
        sos_eoi = _jpeg_sos() + b"\x11\x22\xff\xd9"
        # Valid DRI (seg_len == 4) and DNL (seg_len == 4) pass
        jpg_good_dri_dnl = (
            b"\xff\xd8"
            + b"\xff\xdd" + struct.pack(">HH", 4, 16)
            + b"\xff\xdc" + struct.pack(">HH", 4, 1)
            + _jpeg_sof0()
            + sos_eoi
        )
        self.assertTrue(check_arch_docs._is_valid_jpeg_structure(jpg_good_dri_dnl))
        # Bad DRI / DNL seg_len != 4 rejected
        for bad_marker in (b"\xff\xdd", b"\xff\xdc"):
            bad_jpg = b"\xff\xd8" + bad_marker + struct.pack(">H", 6) + b"\x00\x01\x02\x03" + _jpeg_sof0() + sos_eoi
            self.assertFalse(check_arch_docs._is_valid_jpeg_structure(bad_jpg))
        # Cumulative DQT + DHT >= 64 KiB rejected
        jpg_dqt_dht_smuggle = (
            b"\xff\xd8"
            + b"\xff\xdb" + struct.pack(">H", 32770) + (b"\x01" * 32768)
            + b"\xff\xc4" + struct.pack(">H", 32770) + (b"\x02" * 32768)
            + _jpeg_sof0()
            + sos_eoi
        )
        self.assertFalse(check_arch_docs._is_valid_jpeg_structure(jpg_dqt_dht_smuggle))
        # Duplicate SOF rejected
        jpg_dup_sof = b"\xff\xd8" + _jpeg_sof0() + _jpeg_sof0() + sos_eoi
        self.assertFalse(check_arch_docs._is_valid_jpeg_structure(jpg_dup_sof))
        # SOF with Nf == 0 or mismatched seg_len != 8 + 3 * Nf rejected
        bad_sof_nf0 = b"\xff\xc0" + struct.pack(">HBHHB", 8, 8, 1, 1, 0)
        bad_sof_len = b"\xff\xc0" + struct.pack(">HBHHB", 14, 8, 1, 1, 1) + (b"\x00" * 6)
        self.assertFalse(check_arch_docs._is_valid_jpeg_structure(b"\xff\xd8" + bad_sof_nf0 + sos_eoi))
        self.assertFalse(check_arch_docs._is_valid_jpeg_structure(b"\xff\xd8" + bad_sof_len + sos_eoi))

        # 4. JP2: duplicate jp2c, 64-bit box_len == 1, SIZ csiz == 0 / l_siz != 38 + 3 * csiz
        jp2_sig = b"\x00\x00\x00\x0cjP  \r\n\x87\n"
        ftyp = struct.pack(">I", 20) + b"ftyp" + b"jp2 " + struct.pack(">I", 0) + b"jp2 "
        ihdr = struct.pack(">I", 22) + b"ihdr" + struct.pack(">IIHBBBB", 16, 16, 3, 7, 7, 0, 0)
        jp2h = struct.pack(">I", 8 + len(ihdr)) + b"jp2h" + ihdr
        cs = _jp2_codestream()
        jp2c = struct.pack(">I", 8 + len(cs)) + b"jp2c" + cs
        # Duplicate jp2c rejected
        self.assertFalse(check_arch_docs._is_valid_jp2_structure(jp2_sig + ftyp + jp2h + jp2c + jp2c))
        # 64-bit box_len == 1: valid extended jp2c passes; ext_len < 16 fails
        jp2c_ext = struct.pack(">I", 1) + b"jp2c" + struct.pack(">Q", 16 + len(cs)) + cs
        self.assertTrue(check_arch_docs._is_valid_jp2_structure(jp2_sig + ftyp + jp2h + jp2c_ext))
        jp2c_ext_bad = struct.pack(">I", 1) + b"jp2c" + struct.pack(">Q", 12) + cs
        self.assertFalse(check_arch_docs._is_valid_jp2_structure(jp2_sig + ftyp + jp2h + jp2c_ext_bad))
        # SIZ with csiz == 0 or l_siz != 38 + 3 * csiz rejected
        bad_cs_mismatch = _jp2_codestream(l_siz=44)  # csiz=1 expects 41, not 44
        bad_jp2c_mismatch = struct.pack(">I", 8 + len(bad_cs_mismatch)) + b"jp2c" + bad_cs_mismatch
        self.assertFalse(check_arch_docs._is_valid_jp2_structure(jp2_sig + ftyp + jp2h + bad_jp2c_mismatch))
        siz_csiz0 = struct.pack(">HHIIIIIIIIH", 41, 0, 16, 16, 0, 0, 16, 16, 0, 0, 0) + b"\x07\x01\x01"
        bad_cs_csiz0 = b"\xff\x4f\xff\x51" + siz_csiz0 + b"\xff\xd9"
        bad_jp2c_csiz0 = struct.pack(">I", 8 + len(bad_cs_csiz0)) + b"jp2c" + bad_cs_csiz0
        self.assertFalse(check_arch_docs._is_valid_jp2_structure(jp2_sig + ftyp + jp2h + bad_jp2c_csiz0))

        # 5. Leak-Guard: dotfile .rom/.aml/.zip rejected & OSError handled cleanly
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            (repo / ".rom").write_bytes(b"ok")
            (repo / "sub").mkdir()
            (repo / "sub" / ".zip").write_bytes(b"PK")
            (repo / "unreadable.txt").write_bytes(b"data")
            errs_dot = check_arch_docs.check_firmware_leak_guard(repo, tracked_files=[".rom", "sub/.zip"])
            self.assertTrue(any("`.rom`" in e for e in errs_dot), errs_dot)
            self.assertTrue(any("`.zip`" in e for e in errs_dot), errs_dot)

            with mock.patch("builtins.open", side_effect=PermissionError("denied")):
                errs_os = check_arch_docs.check_firmware_leak_guard(repo, tracked_files=["unreadable.txt"])
            self.assertTrue(any("unable to read tracked file" in e and "denied" in e for e in errs_os), errs_os)

        # 6. check_dod_arithmetic anchors to ^### 5.1. and CLI release-gate requires --target-release
        inline_mention = "See ### 5.1. DoD (39 пунктов) in prose\nBLOCKED\n"
        dod_inline_errs = check_arch_docs.check_dod_arithmetic(inline_mention)
        self.assertTrue(any("Missing §5.1 DoD total count" in e for e in dod_inline_errs), dod_inline_errs)

        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            with self.assertRaises(SystemExit) as ctx:
                check_arch_docs.main(["--mode", "release-gate"])
        self.assertEqual(ctx.exception.code, 2)
        self.assertIn("--target-release is required with --mode release-gate", stderr.getvalue())

    def test_r6_round5_release_gate_negative_cases(self) -> None:
        ed_pk = "11" * 32
        ml_pk = "22" * 2592
        fp = check_arch_docs.compute_hybrid_key_fingerprint(ed_pk, ml_pk)
        rev_actual = "a" * 40
        rev_expected = "b" * 40

        with tempfile.TemporaryDirectory() as td:
            repo = Path(td) / "repo"
            ev_dir = repo / "evidence"
            ev_dir.mkdir(parents=True)
            art_bytes = b"sample evidence log\n"
            (ev_dir / "art.log").write_bytes(art_bytes)
            art_sha = hashlib.sha256(art_bytes).hexdigest()

            (ev_dir / "trust_anchors.json").write_text(
                json.dumps(
                    {
                        "schema_version": 3,
                        "registry_epoch": 1,
                        "trust_floor_epoch": 1,
                        "signers": [
                            {
                                "key_id": "signer-v3",
                                "algorithm": "hybrid-ed25519-ml-dsa-87",
                                "ed25519_public_key_hex": ed_pk,
                                "ml_dsa_87_public_key_hex": ml_pk,
                                "key_fingerprint_sha256": fp,
                                "status": "active",
                                "created_at_epoch": 1,
                                "expires_at_epoch": 1000,
                                "allowed_workflows": [".github/workflows/build.yml"],
                            }
                        ],
                    }
                ),
                encoding="utf-8",
            )

            def base_rec(**overrides) -> dict:
                rec = {
                    "schema_version": 3,
                    "requirement_id": "V2.REQ",
                    "target_release": "2.0.0",
                    "workflow": ".github/workflows/build.yml",
                    "status": "passed",
                    "release_revision": rev_actual,
                    "artifact_path": "evidence/art.log",
                    "artifact_sha256": art_sha,
                    "signer_key_id": "signer-v3",
                    "signature_algorithm": "hybrid-ed25519-ml-dsa-87",
                    "ed25519_signature_hex": "33" * 64,
                    "ml_dsa_87_signature_hex": "44" * 4627,
                }
                rec.update(overrides)
                return rec

            def run_case(rec: dict, *, req_release: str = "2.0.0", target_release: str = "2.0.0", expected_rev: str = rev_actual, evidence_list: list[str] | None = None) -> list[str]:
                (ev_dir / "V2.REQ.evidence.json").write_text(json.dumps(rec), encoding="utf-8")
                toml_data = {
                    "requirement": [
                        {
                            "id": "V2.REQ",
                            "release": req_release,
                            "status": "verified",
                            "evidence_status": "verified",
                            "evidence": evidence_list
                            if evidence_list is not None
                            else ["evidence:evidence/V2.REQ.evidence.json"],
                        }
                    ]
                }
                return check_arch_docs.check_release_evidence_gate(
                    toml_data, target_release, repo_root=repo, expected_revision=expected_rev
                )

            # 1. Cross-release downgrade (2.0.0 req satisfied by 1.2.0 evidence record)
            errs_down = run_case(base_rec(target_release="1.2.0"))
            self.assertTrue(any("does not satisfy `2.0.0`" in e for e in errs_down), errs_down)

            # 2. status != "passed"
            errs_status = run_case(base_rec(status="failed"))
            self.assertTrue(any("status is `failed` (must be `passed`)" in e for e in errs_status), errs_status)

            # 3. schema_version: true (JSON bool must not pass int check)
            errs_bool = run_case(base_rec(schema_version=True))
            self.assertTrue(any("unsupported schema_version `True`" in e for e in errs_bool), errs_bool)

            # 4. --expected-revision mismatch
            errs_rev = run_case(base_rec(), expected_rev=rev_expected)
            self.assertTrue(any(f"`{rev_actual}` != expected `{rev_expected}`" in e for e in errs_rev), errs_rev)

            # 5. Mixed evidence list: valid signed record + .md doc entry must still reject the .md entry
            with mock.patch.object(
                check_arch_docs, "_verify_hybrid_pqc_signature_detailed", return_value=(True, None)
            ):
                errs_mixed = run_case(
                    base_rec(),
                    evidence_list=["evidence:evidence/V2.REQ.evidence.json", "docs/README.md"],
                )
            self.assertTrue(any("fake or doc-only evidence rejected" in e and "docs/README.md" in e for e in errs_mixed), errs_mixed)

    def test_r6_round6_jpeg_sos_ico_overlap_png_adam7_cap_and_webp_bits(self) -> None:
        # 1. JPEG SOS: valid 8-byte Ns=1, valid repeating SOS (multi-scan), oversized/malformed SOS rejected
        valid_multi_sos = (
            b"\xff\xd8"
            + _jpeg_sof0(nf=1)
            + _jpeg_sos(ns=1) + b"\x11\x22"
            + _jpeg_sos(ns=1) + b"\x33\x44"
            + b"\xff\xd9"
        )
        self.assertTrue(check_arch_docs._is_valid_jpeg_structure(valid_multi_sos))

        # Oversized SOS (seg_len != 6 + 2 * Ns) rejected on first and on repeating SOS
        oversized_sos = b"\xff\xda" + struct.pack(">HB", 20, 1) + b"\x01\x00" + b"\x00\x3f\x00" + (b"\x00" * 12)
        self.assertFalse(
            check_arch_docs._is_valid_jpeg_structure(b"\xff\xd8" + _jpeg_sof0(nf=1) + oversized_sos + b"\x11\xff\xd9")
        )
        self.assertFalse(
            check_arch_docs._is_valid_jpeg_structure(
                b"\xff\xd8" + _jpeg_sof0(nf=1) + _jpeg_sos(ns=1) + b"\x11" + oversized_sos + b"\x22\xff\xd9"
            )
        )
        # SOS with seg_len < 8, Ns == 0, Ns > sof_nf, Ns > 4 rejected
        short_sos = b"\xff\xda" + struct.pack(">H", 4) + b"\x00\x01"
        ns0_sos = b"\xff\xda" + struct.pack(">HB", 6, 0) + b"\x00\x3f\x00"
        ns2_sos = _jpeg_sos(ns=2)
        ns5_sos = _jpeg_sos(ns=5)
        self.assertFalse(check_arch_docs._is_valid_jpeg_structure(b"\xff\xd8" + _jpeg_sof0(nf=1) + short_sos + b"\x11\xff\xd9"))
        self.assertFalse(check_arch_docs._is_valid_jpeg_structure(b"\xff\xd8" + _jpeg_sof0(nf=1) + ns0_sos + b"\x11\xff\xd9"))
        self.assertFalse(check_arch_docs._is_valid_jpeg_structure(b"\xff\xd8" + _jpeg_sof0(nf=1) + ns2_sos + b"\x11\xff\xd9"))
        self.assertFalse(check_arch_docs._is_valid_jpeg_structure(b"\xff\xd8" + _jpeg_sof0(nf=5) + ns5_sos + b"\x11\xff\xd9"))

        # 2. ICO overlap-before-parse: overlapping entries rejected BEFORE PNG/DIB parsing is invoked
        valid_png = _make_valid_png(2, 2)
        dir_end = 6 + 2 * 16
        overlap_ico = (
            struct.pack("<HHH", 0, 1, 2)
            + struct.pack("<BBBBHHII", 2, 2, 0, 0, 1, 32, len(valid_png), dir_end)
            + struct.pack("<BBBBHHII", 2, 2, 0, 0, 1, 32, len(valid_png), dir_end)
            + valid_png
        )
        with (
            mock.patch.object(check_arch_docs, "_is_valid_png_structure") as mock_png,
            mock.patch.object(check_arch_docs, "_is_valid_ico_dib") as mock_dib,
        ):
            self.assertFalse(check_arch_docs._is_valid_ico_structure(overlap_ico, check_acpi=False))
            mock_png.assert_not_called()
            mock_dib.assert_not_called()

        # 3. Adam7 interlaced PNG: valid exact size passes; wrong decompressed size rejected
        adam7_w, adam7_h = 5, 5
        adam7_expected = check_arch_docs._png_expected_decompressed_size(adam7_w, adam7_h, 8, 2, 1)
        adam7_ihdr = struct.pack(">IIBBBBB", adam7_w, adam7_h, 8, 2, 0, 0, 1)
        valid_adam7_png = (
            b"\x89PNG\r\n\x1a\n"
            + _png_chunk(b"IHDR", adam7_ihdr)
            + _png_chunk(b"IDAT", zlib.compress(b"\x00" * adam7_expected))
            + _png_chunk(b"IEND", b"")
        )
        self.assertTrue(check_arch_docs._is_valid_png_structure(valid_adam7_png))
        bad_adam7_png = (
            b"\x89PNG\r\n\x1a\n"
            + _png_chunk(b"IHDR", adam7_ihdr)
            + _png_chunk(b"IDAT", zlib.compress(b"\x00" * (adam7_expected + 1)))
            + _png_chunk(b"IEND", b"")
        )
        self.assertFalse(check_arch_docs._is_valid_png_structure(bad_adam7_png))

        # 4. PNG >64 MiB decompression cap rejected
        huge_ihdr = struct.pack(">IIBBBBB", 4096, 6000, 8, 2, 0, 0, 0)  # ~73.7 MiB > 64 MiB
        huge_png = (
            b"\x89PNG\r\n\x1a\n"
            + _png_chunk(b"IHDR", huge_ihdr)
            + _png_chunk(b"IDAT", zlib.compress(b"\x00" * 16))
            + _png_chunk(b"IEND", b"")
        )
        self.assertFalse(check_arch_docs._is_valid_png_structure(huge_png))

        # 5. WebP: VP8 frame_type bit 0 != 0 and VP8L version_number != 0 rejected (top-level & ANMF)
        def wrap_webp(body: bytes) -> bytes:
            return b"RIFF" + struct.pack("<I", len(body)) + body

        bad_vp8_inter = b"\x11\x00\x00\x9d\x01\x2a\x01\x00\x01\x00"  # bit 0 == 1 (interframe)
        bad_vp8l_ver = b"\x2f\x00\x00\x00\x20"  # (0x20 >> 5) == 1 != 0
        self.assertFalse(
            check_arch_docs._is_valid_webp_structure(
                wrap_webp(b"WEBP" + b"VP8 " + struct.pack("<I", len(bad_vp8_inter)) + bad_vp8_inter)
            )
        )
        self.assertFalse(
            check_arch_docs._is_valid_webp_structure(
                wrap_webp(b"WEBP" + b"VP8L" + struct.pack("<I", len(bad_vp8l_ver)) + bad_vp8l_ver + b"\x00")
            )
        )
        vp8x_chunk = b"VP8X" + struct.pack("<I", 10) + (b"\x00" * 10)
        anim_chunk = b"ANIM" + struct.pack("<I", 6) + (b"\x00" * 6)
        anmf_bad_vp8_payload = (b"\x00" * 16) + b"VP8 " + struct.pack("<I", len(bad_vp8_inter)) + bad_vp8_inter
        anmf_bad_vp8l_payload = (b"\x00" * 16) + b"VP8L" + struct.pack("<I", len(bad_vp8l_ver)) + bad_vp8l_ver
        self.assertFalse(
            check_arch_docs._is_valid_webp_structure(
                wrap_webp(b"WEBP" + vp8x_chunk + anim_chunk + b"ANMF" + struct.pack("<I", len(anmf_bad_vp8_payload)) + anmf_bad_vp8_payload)
            )
        )
        self.assertFalse(
            check_arch_docs._is_valid_webp_structure(
                wrap_webp(b"WEBP" + vp8x_chunk + anim_chunk + b"ANMF" + struct.pack("<I", len(anmf_bad_vp8l_payload)) + anmf_bad_vp8l_payload + b"\x00")
            )
        )

    def test_r6_round6_symlink_dir_path_guards_dbus_old_plan_cli_nongit_and_design_evidence(self) -> None:
        # 1. Leak-Guard intermediate symlink directory escape & _resolve_repo_relative_file guards
        with tempfile.TemporaryDirectory() as td:
            outside = Path(td) / "outside"
            outside.mkdir()
            (outside / "secret.txt").write_bytes(b"ok")
            repo = Path(td) / "repo"
            repo.mkdir()
            if os.name != "nt":
                (repo / "linkdir").symlink_to(outside, target_is_directory=True)
                errs_symdir = check_arch_docs.check_firmware_leak_guard(repo, tracked_files=["linkdir/secret.txt"])
                self.assertTrue(any("outside repository root" in e for e in errs_symdir), errs_symdir)

            (repo / "ok.txt").write_text("ok", encoding="utf-8")
            self.assertIsNone(check_arch_docs._resolve_repo_relative_file(repo, str(repo / "ok.txt")))
            self.assertIsNone(check_arch_docs._resolve_repo_relative_file(repo, "sub\\ok.txt"))

        # 2. M16_REL and MIGRATION_REL D-Bus parity mismatch & OLD_PLAN_NAME checks
        with tempfile.TemporaryDirectory() as td:
            copy_root = Path(td) / "repo"
            _copy_minimal_repo_fixture(copy_root)
            m16_path = copy_root / check_arch_docs.M16_REL
            m16_path.write_text(
                m16_path.read_text(encoding="utf-8").replace("D-Bus/IPC методов и ", "D-Bus/IPC методов и 999"),
                encoding="utf-8",
            )
            mig_path = copy_root / check_arch_docs.MIGRATION_REL
            mig_path.write_text(
                mig_path.read_text(encoding="utf-8").replace("D-Bus методов + ", "D-Bus методов + 999"),
                encoding="utf-8",
            )
            (copy_root / "docs/architecture" / check_arch_docs.OLD_PLAN_NAME).write_text("stale", encoding="utf-8")
            (copy_root / "README.md").write_text(f"Ref {check_arch_docs.OLD_PLAN_NAME}\n", encoding="utf-8")
            errs = check_arch_docs.check_repo_consistency(copy_root, mode="design")
            self.assertTrue(any(f"{check_arch_docs.M16_REL} out of sync" in e for e in errs), errs)
            self.assertTrue(any(f"{check_arch_docs.MIGRATION_REL} missing exact live D-Bus count" in e for e in errs), errs)
            self.assertTrue(any("Old versioned plan file still exists" in e for e in errs), errs)
            self.assertTrue(any(f"Stale reference to `{check_arch_docs.OLD_PLAN_NAME}`" in e for e in errs), errs)

        # 3. CLI --mode design rejects --trust-anchors, --expected-revision, --pqc-verifier; --expected-revision validates HEX_40_RE
        for flag_args in (
            ["--mode", "design", "--trust-anchors", "evidence/trust_anchors.json"],
            ["--mode", "design", "--expected-revision", "a" * 40],
            ["--mode", "design", "--pqc-verifier", "/bin/true"],
            ["--mode", "release-gate", "--target-release", "1.2.0", "--expected-revision", "not-a-sha"],
        ):
            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr):
                with self.assertRaises(SystemExit) as ctx:
                    check_arch_docs.main(flag_args)
            self.assertEqual(ctx.exception.code, 2, f"Expected exit 2 for {flag_args}, stderr={stderr.getvalue()}")

        # 4. Non-git release-gate without --expected-revision fails; with --expected-revision passes
        ed_pk = "11" * 32
        ml_pk = "22" * 2592
        fp = check_arch_docs.compute_hybrid_key_fingerprint(ed_pk, ml_pk)
        rev = "c" * 40
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td) / "nongit_repo"
            ev_dir = repo / "evidence"
            ev_dir.mkdir(parents=True)
            art_bytes = b"non-git artifact\n"
            (ev_dir / "art.log").write_bytes(art_bytes)
            art_sha = hashlib.sha256(art_bytes).hexdigest()
            (ev_dir / "trust_anchors.json").write_text(
                json.dumps(
                    {
                        "schema_version": 3,
                        "registry_epoch": 1,
                        "trust_floor_epoch": 1,
                        "signers": [
                            {
                                "key_id": "signer-ng",
                                "algorithm": "hybrid-ed25519-ml-dsa-87",
                                "ed25519_public_key_hex": ed_pk,
                                "ml_dsa_87_public_key_hex": ml_pk,
                                "key_fingerprint_sha256": fp,
                                "status": "active",
                                "created_at_epoch": 1,
                                "expires_at_epoch": 1000,
                                "allowed_workflows": ["ci.yml"],
                            }
                        ],
                    }
                ),
                encoding="utf-8",
            )
            (ev_dir / "REQ.NG.evidence.json").write_text(
                json.dumps(
                    {
                        "schema_version": 3,
                        "requirement_id": "REQ.NG",
                        "target_release": "1.2.0",
                        "workflow": "ci.yml",
                        "status": "passed",
                        "release_revision": rev,
                        "artifact_path": "evidence/art.log",
                        "artifact_sha256": art_sha,
                        "signer_key_id": "signer-ng",
                        "signature_algorithm": "hybrid-ed25519-ml-dsa-87",
                        "ed25519_signature_hex": "33" * 64,
                        "ml_dsa_87_signature_hex": "44" * 4627,
                    }
                ),
                encoding="utf-8",
            )
            toml_data = {
                "requirement": [
                    {
                        "id": "REQ.NG",
                        "release": "1.2.0",
                        "status": "verified",
                        "evidence_status": "verified",
                        "evidence": ["evidence:evidence/REQ.NG.evidence.json"],
                    }
                ]
            }
            with mock.patch.object(
                check_arch_docs, "_verify_hybrid_pqc_signature_detailed", return_value=(True, None)
            ):
                errs_no_git = check_arch_docs.check_release_evidence_gate(
                    toml_data, "1.2.0", repo_root=repo, expected_revision=None
                )
                self.assertTrue(any("without a Git repository" in e for e in errs_no_git), errs_no_git)
                errs_with_rev = check_arch_docs.check_release_evidence_gate(
                    toml_data, "1.2.0", repo_root=repo, expected_revision=rev
                )
                self.assertEqual(errs_with_rev, [], errs_with_rev)

        # 5. Design-mode evidence integrity check validates trust_anchors & existing evidence/*.evidence.json without requiring HEAD revision
        with tempfile.TemporaryDirectory() as td:
            copy_root = Path(td) / "design_ev_repo"
            _copy_minimal_repo_fixture(copy_root)
            # Valid copy (non-git, so release_revision != HEAD) must pass design mode
            errs_ok = check_arch_docs.check_repo_consistency(copy_root, mode="design")
            self.assertEqual(errs_ok, [], errs_ok)
            # Tampering artifact_sha256 in a referenced evidence file must fail design mode
            ev_file = copy_root / "evidence" / "STAND.DRIVER.evidence.json"
            rec = json.loads(ev_file.read_text(encoding="utf-8"))
            rec["artifact_sha256"] = "0" * 64
            ev_file.write_text(json.dumps(rec), encoding="utf-8")
            errs_bad_sha = check_arch_docs.check_repo_consistency(copy_root, mode="design")
            self.assertTrue(any("artifact SHA-256 mismatch" in e for e in errs_bad_sha), errs_bad_sha)


    def test_r7_png_compressed_metadata_decompression_and_asl_leak_detection(self) -> None:
        ihdr = struct.pack(">IIBBBBB", 2, 2, 8, 2, 0, 0, 0)
        idat = zlib.compress((b"\x00" + b"\x10\x20\x30" * 2) * 2)

        def make_png_with_chunk(chunk_type: bytes, payload: bytes) -> bytes:
            return (
                b"\x89PNG\r\n\x1a\n"
                + _png_chunk(b"IHDR", ihdr)
                + _png_chunk(chunk_type, payload)
                + _png_chunk(b"IDAT", idat)
                + _png_chunk(b"IEND", b"")
            )

        # Benign compressed zTXt, iCCP, compressed iTXt, and uncompressed iTXt pass
        self.assertTrue(
            check_arch_docs._is_valid_png_structure(
                make_png_with_chunk(b"zTXt", b"Comment\x00\x00" + zlib.compress(b"benign note"))
            )
        )
        self.assertTrue(
            check_arch_docs._is_valid_png_structure(
                make_png_with_chunk(b"iCCP", b"sRGB\x00\x00" + zlib.compress(b"icc-profile-bytes"))
            )
        )
        self.assertTrue(
            check_arch_docs._is_valid_png_structure(
                make_png_with_chunk(b"iTXt", b"Comment\x00\x01\x00en\x00\x00" + zlib.compress(b"benign itxt"))
            )
        )
        self.assertTrue(
            check_arch_docs._is_valid_png_structure(
                make_png_with_chunk(b"iTXt", b"Comment\x00\x00\x00en\x00\x00plain text")
            )
        )

        # Zip-bomb / >64 KiB uncompressed payload in zTXt, iCCP, and compressed iTXt rejected
        big_z = zlib.compress(b"A" * (check_arch_docs.LEAK_GUARD_MAX_BINARY_BYTES + 1024))
        self.assertLess(len(big_z), 1024)
        for ctype, payload in (
            (b"zTXt", b"Comment\x00\x00" + big_z),
            (b"iCCP", b"sRGB\x00\x00" + big_z),
            (b"iTXt", b"Comment\x00\x01\x00\x00\x00" + big_z),
        ):
            self.assertFalse(check_arch_docs._is_valid_png_structure(make_png_with_chunk(ctype, payload)))

        # Corrupt zlib stream rejected
        self.assertFalse(
            check_arch_docs._is_valid_png_structure(
                make_png_with_chunk(b"zTXt", b"Comment\x00\x00\x78\x9c\xff\xff\xff")
            )
        )

        # ASL/ACPI signatures hidden in compressed zTXt/iCCP/iTXt rejected in both PNG validator and leak guard
        asl_payload = zlib.compress(b"Definition" + b'Block ("dsdt.aml", "DSDT", 2, "OEM", "ID", 1) {}')
        ec_payload = zlib.compress(b"Operation" + b"Region (EC0, EmbeddedControl, 0x00, 0x100)")
        acpi_hdr = bytearray(36)
        acpi_hdr[0:4] = b"DSDT"
        acpi_hdr[4:8] = (36).to_bytes(4, "little")
        acpi_payload = zlib.compress(bytes(acpi_hdr))

        for ctype, payload in (
            (b"zTXt", b"Comment\x00\x00" + asl_payload),
            (b"iCCP", b"sRGB\x00\x00" + ec_payload),
            (b"iTXt", b"Comment\x00\x01\x00\x00\x00" + acpi_payload),
        ):
            png_bytes = make_png_with_chunk(ctype, payload)
            self.assertFalse(check_arch_docs._is_valid_png_structure(png_bytes, check_acpi=False))
            with tempfile.TemporaryDirectory() as td:
                repo = Path(td)
                (repo / "assets").mkdir()
                (repo / "assets" / "leak.png").write_bytes(png_bytes)
                errs = check_arch_docs.check_firmware_leak_guard(repo, tracked_files=["assets/leak.png"])
                self.assertTrue(any("compressed PNG" in e for e in errs), errs)

    def test_r7_webp_jp2_bitstream_bounds_and_combined_budgets(self) -> None:
        def wrap_webp(body: bytes) -> bytes:
            return b"RIFF" + struct.pack("<I", len(body)) + body

        vp8_1x1 = b"VP8 " + struct.pack("<I", 10) + b"\x10\x00\x00\x9d\x01\x2a\x01\x00\x01\x00"
        vp8l_1x1 = b"VP8L" + struct.pack("<I", 5) + b"\x2f\x00\x00\x00\x00" + b"\x00"
        vp8x = b"VP8X" + struct.pack("<I", 10) + (b"\x00" * 10)
        anim = b"ANIM" + struct.pack("<I", 6) + (b"\x00" * 6)
        anmf_payload = (b"\x00" * 16) + vp8_1x1
        anmf = b"ANMF" + struct.pack("<I", len(anmf_payload)) + anmf_payload

        # WebP: duplicate VP8 / VP8L and mixing VP8/VP8L with ANMF rejected
        self.assertTrue(check_arch_docs._is_valid_webp_structure(wrap_webp(b"WEBP" + vp8_1x1)))
        self.assertTrue(check_arch_docs._is_valid_webp_structure(wrap_webp(b"WEBP" + vp8l_1x1)))
        self.assertFalse(check_arch_docs._is_valid_webp_structure(wrap_webp(b"WEBP" + vp8_1x1 + vp8_1x1)))
        self.assertFalse(check_arch_docs._is_valid_webp_structure(wrap_webp(b"WEBP" + vp8l_1x1 + vp8l_1x1)))
        self.assertFalse(check_arch_docs._is_valid_webp_structure(wrap_webp(b"WEBP" + vp8_1x1 + vp8l_1x1)))
        self.assertFalse(check_arch_docs._is_valid_webp_structure(wrap_webp(b"WEBP" + vp8x + anim + vp8_1x1 + anmf)))
        self.assertFalse(check_arch_docs._is_valid_webp_structure(wrap_webp(b"WEBP" + vp8x + anim + anmf + vp8_1x1)))
        self.assertFalse(check_arch_docs._is_valid_webp_structure(wrap_webp(b"WEBP" + vp8x + anim + anmf + vp8l_1x1)))

        # Bitstream size upper bound: > max(4096, w * h * 4) rejected for WebP, JPEG, JP2
        oversized_vp8 = b"VP8 " + struct.pack("<I", 4098) + b"\x10\x00\x00\x9d\x01\x2a\x01\x00\x01\x00" + (b"\x00" * 4088)
        oversized_vp8l = b"VP8L" + struct.pack("<I", 4098) + b"\x2f\x00\x00\x00\x00" + (b"\x00" * 4093)
        self.assertFalse(check_arch_docs._is_valid_webp_structure(wrap_webp(b"WEBP" + oversized_vp8)))
        self.assertFalse(check_arch_docs._is_valid_webp_structure(wrap_webp(b"WEBP" + oversized_vp8l)))

        oversized_jpg = b"\xff\xd8" + _jpeg_sof0(height=1, width=1, nf=1) + _jpeg_sos(ns=1) + (b"\x11" * 4097) + b"\xff\xd9"
        self.assertFalse(check_arch_docs._is_valid_jpeg_structure(oversized_jpg))

        jp2_sig = b"\x00\x00\x00\x0cjP  \r\n\x87\n"
        ftyp = struct.pack(">I", 20) + b"ftyp" + b"jp2 " + struct.pack(">I", 0) + b"jp2 "
        ihdr = struct.pack(">I", 22) + b"ihdr" + struct.pack(">IIHBBBB", 16, 16, 3, 7, 7, 0, 0)
        jp2h = struct.pack(">I", 8 + len(ihdr)) + b"jp2h" + ihdr

        # JP2: ihdr/SIZ dimension mismatch, missing COD/QCD/SOT, and oversized bitstream rejected
        for bad_cs in (
            _jp2_codestream(xsiz=32, ysiz=16),
            _jp2_codestream(xsiz=16, ysiz=32),
            _jp2_codestream(include_cod=False),
            _jp2_codestream(include_qcd=False),
            _jp2_codestream(include_sot=False),
            _jp2_codestream(extra=b"\x00" * 4096),
        ):
            jp2c = struct.pack(">I", 8 + len(bad_cs)) + b"jp2c" + bad_cs
            self.assertFalse(check_arch_docs._is_valid_jp2_structure(jp2_sig + ftyp + jp2h + jp2c))

        # Combined budget: JPEG metadata_bytes + table_bytes >= 64 KiB rejected
        half = 34 * 1024
        app1 = b"\xff\xe1" + struct.pack(">H", half) + (b"\x00" * (half - 2))
        dqt = b"\xff\xdb" + struct.pack(">H", half) + (b"\x00" * (half - 2))
        split_jpg = b"\xff\xd8" + app1 + dqt + _jpeg_sof0(1, 1, 1) + _jpeg_sos(1) + b"\x11\xff\xd9"
        self.assertFalse(check_arch_docs._is_valid_jpeg_structure(split_jpg))

        # Combined budget: WebP metadata_bytes + alph_bytes >= 64 KiB rejected (top-level & ANMF)
        exif = b"EXIF" + struct.pack("<I", half) + (b"\x00" * half)
        alph = b"ALPH" + struct.pack("<I", half) + (b"\x00" * half)
        self.assertFalse(check_arch_docs._is_valid_webp_structure(wrap_webp(b"WEBP" + vp8x + exif + alph + vp8_1x1)))
        anmf_alph_payload = (b"\x00" * 16) + alph + vp8_1x1
        anmf_alph = b"ANMF" + struct.pack("<I", len(anmf_alph_payload)) + anmf_alph_payload
        self.assertFalse(check_arch_docs._is_valid_webp_structure(wrap_webp(b"WEBP" + vp8x + anim + exif + anmf_alph)))

    def test_r7_ico_icns_cumulative_budget_and_ico_caps(self) -> None:
        # ICO count > 256 rejected
        png_1x1 = _make_valid_png(1, 1)
        count = 257
        dir_end = 6 + count * 16
        entries = b""
        payloads = b""
        off = dir_end
        for _ in range(count):
            entries += struct.pack("<BBBBHHII", 1, 1, 0, 0, 1, 32, len(png_1x1), off)
            payloads += png_1x1
            off += len(png_1x1)
        too_many_ico = struct.pack("<HHH", 0, 1, count) + entries + payloads
        self.assertFalse(check_arch_docs._is_valid_ico_structure(too_many_ico))

        # ICO PNG width/height > 256 rejected; 256x1 passes
        png_257 = _make_valid_png(257, 1)
        ico_257 = (
            struct.pack("<HHH", 0, 1, 1)
            + struct.pack("<BBBBHHII", 0, 1, 0, 0, 1, 32, len(png_257), 22)
            + png_257
        )
        self.assertFalse(check_arch_docs._is_valid_ico_structure(ico_257))
        png_256 = _make_valid_png(256, 1)
        ico_256 = (
            struct.pack("<HHH", 0, 1, 1)
            + struct.pack("<BBBBHHII", 0, 1, 0, 0, 1, 32, len(png_256), 22)
            + png_256
        )
        self.assertTrue(check_arch_docs._is_valid_ico_structure(ico_256))

        # Shared cumulative decompression budget across multi-entry ICO and ICNS
        # Each 10x10 RGB PNG decompresses to 10 * (1 + 30) = 310 bytes. Two entries = 620 > 500.
        png_10 = _make_valid_png(10, 10)
        ico_2 = (
            struct.pack("<HHH", 0, 1, 2)
            + struct.pack("<BBBBHHII", 10, 10, 0, 0, 1, 32, len(png_10), 6 + 32)
            + struct.pack("<BBBBHHII", 10, 10, 0, 0, 1, 32, len(png_10), 6 + 32 + len(png_10))
            + png_10
            + png_10
        )
        e1 = b"ic07" + struct.pack(">I", 8 + len(png_10)) + png_10
        e2 = b"ic08" + struct.pack(">I", 8 + len(png_10)) + png_10
        icns_2 = b"icns" + struct.pack(">I", 8 + len(e1) + len(e2)) + e1 + e2
        with mock.patch.object(check_arch_docs, "PNG_MAX_DECOMPRESSED_BYTES", 500):
            self.assertTrue(check_arch_docs._is_valid_png_structure(png_10))
            self.assertFalse(check_arch_docs._is_valid_ico_structure(ico_2))
            self.assertFalse(check_arch_docs._is_valid_icns_structure(icns_2))

    def test_r7_iasl_comments_git_safe_dir_transition_evidence_and_p3_fixes(self) -> None:
        # 1. IASL /* ... */ and // comments stripped before ASL matching
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            (repo / "block_comment.txt").write_text(
                "Definition" + 'Block /* obfuscated */ ("dsdt.aml", "DSDT", 2, "OEM", "ID", 1) {}\n',
                encoding="utf-8",
            )
            (repo / "line_comment.txt").write_text(
                "Operation" + "Region (/* ) */ EC0, // split\n EmbeddedControl, 0x00, 0x100)\n",
                encoding="utf-8",
            )
            errs = check_arch_docs.check_firmware_leak_guard(
                repo, tracked_files=["block_comment.txt", "line_comment.txt"]
            )
            self.assertTrue(any("DefinitionBlock" in e and "block_comment.txt" in e for e in errs), errs)
            self.assertTrue(any("EmbeddedControl" in e and "line_comment.txt" in e for e in errs), errs)

            # NUL byte in rel path rejected cleanly without ValueError
            errs_nul = check_arch_docs.check_firmware_leak_guard(repo, tracked_files=["bad\x00path.txt"])
            self.assertTrue(any("NUL byte" in e for e in errs_nul), errs_nul)

        # 2. git -c safe.directory=... passed and fail-closed when .git exists
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td) / "gitrepo"
            (repo / ".git").mkdir(parents=True)
            (repo / "a.txt").write_text("ok\n", encoding="utf-8")
            expected_safe = f"safe.directory={repo.resolve()}"
            seen_cmds: list[list[str]] = []

            def fake_run(cmd, **kwargs):
                seen_cmds.append(list(cmd))
                return subprocess.CompletedProcess(cmd, 128, stdout=b"", stderr=b"dubious ownership")

            with mock.patch.object(check_arch_docs.subprocess, "run", side_effect=fake_run):
                with self.assertRaises(RuntimeError):
                    check_arch_docs._list_tracked_files(repo)
                errs_git = check_arch_docs.check_firmware_leak_guard(repo)
                self.assertTrue(any("git ls-files failed" in e for e in errs_git), errs_git)
                self.assertFalse(check_arch_docs._verify_git_head_revision(repo, "a" * 40, {}))
            self.assertTrue(all("-c" in c and expected_safe in c for c in seen_cmds), seen_cmds)

        # 3. check_transition_closure nested parens & broadened {[^}]+} set pattern
        variants = {"NotStarted", "Dispatched"}
        nested = "- Transition: NotStarted (outer (inner) note) -> GhostNested\n"
        errs_nested = check_arch_docs.check_transition_closure(nested, variants)
        self.assertTrue(any("GhostNested" in e for e in errs_nested), errs_nested)
        broad_set = "- Transition: {NotStarted, Ghost-Hyphen} -> Dispatched\n"
        errs_set = check_arch_docs.check_transition_closure(broad_set, variants)
        self.assertTrue(any("Ghost-Hyphen" in e for e in errs_set), errs_set)

        # 4. Design-mode broken evidence path & unified .evidence.json suffix rules
        with tempfile.TemporaryDirectory() as td:
            copy_root = Path(td) / "design_broken_ev"
            _copy_minimal_repo_fixture(copy_root)
            toml_path = copy_root / check_arch_docs.TRACEABILITY_REL
            toml_text = toml_path.read_text(encoding="utf-8")
            toml_path.write_text(
                toml_text.replace(
                    "evidence:evidence/STAND.DRIVER.evidence.json",
                    "evidence:evidence/DOES_NOT_EXIST.evidence.json",
                ),
                encoding="utf-8",
            )
            errs_missing_ev = check_arch_docs.check_repo_consistency(copy_root, mode="design")
            self.assertTrue(
                any("DOES_NOT_EXIST.evidence.json" in e and "does not resolve" in e for e in errs_missing_ev),
                errs_missing_ev,
            )

        # Release-gate rejects evidence: prefix lacking .evidence.json suffix
        bad_suffix_toml = {
            "requirement": [
                {
                    "id": "M16.CORE",
                    "release": "1.2.0",
                    "status": "verified",
                    "evidence_status": "verified",
                    "evidence": ["evidence:evidence/not_valid_suffix.json"],
                }
            ]
        }
        errs_suffix = check_arch_docs.check_release_evidence_gate(bad_suffix_toml, "1.2.0")
        self.assertTrue(
            any("unverified or non-signed evidence entry rejected" in e for e in errs_suffix),
            errs_suffix,
        )

        # 5. P3: // comments in VERSIONED_MANIFESTS, indented } in WriteState, \bBLOCKED\b in §5.1.1, os.X_OK in _resolve_ucc_e6_verify_bin
        xtask_sample = """
        const VERSIONED_MANIFESTS: [ManifestKind; 2] = [
            ManifestKind::Cargo,
            // ManifestKind::CommentedOut,
            ManifestKind::Pkgbuild,
        ];
        """
        self.assertEqual(check_arch_docs.parse_versioned_manifests_count(xtask_sample), 2)

        indented_enum = """
        ```rust
        pub enum WriteState {
            NotStarted,
            Dispatched,
            }
        ```
        """
        self.assertEqual(
            check_arch_docs.parse_writestate_variants(indented_enum),
            {"NotStarted", "Dispatched"},
        )

        dod_unblocked = """
### 5.1. DoD (2 пунктов)

1. **A (2):** ok

#### 5.1.1. Policy
UNBLOCKED only here
"""
        errs_dod = check_arch_docs.check_dod_arithmetic(dod_unblocked)
        self.assertTrue(any("BLOCKED" in e for e in errs_dod), errs_dod)

        if os.name != "nt":
            with tempfile.TemporaryDirectory() as td:
                cand_bin = Path(td) / "ucc-e6-verify"
                cand_bin.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
                with mock.patch.dict(os.environ, {"UCC_E6_VERIFY_BIN": str(cand_bin)}):
                    with mock.patch.object(os, "access", return_value=False):
                        self.assertIsNone(self._resolve_ucc_e6_verify_bin())
                    with mock.patch.object(os, "access", return_value=True):
                        self.assertEqual(self._resolve_ucc_e6_verify_bin(), cand_bin)


    def test_r8_iasl_string_url_embedded_png_jpeg_webp_and_gate_fixes(self) -> None:
        # (a) DefinitionBlock / OperationRegion after https://... and "/*"
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            (repo / "url_def.txt").write_text(
                'See https://example.com/spec Definition' + 'Block ("dsdt.aml", "DSDT", 2, "OEM", "ID", 1) {}\n',
                encoding="utf-8",
            )
            (repo / "url_opreg.txt").write_text(
                "Ref https://example.com/ec Operation" + "Region (EC0, EmbeddedControl, 0x00, 0x100)\n",
                encoding="utf-8",
            )
            (repo / "str_block_def.txt").write_text(
                'x = "/*"; Definition' + 'Block /* obfuscated */ ("dsdt.aml", "DSDT", 2, "OEM", "ID", 1) {} // */\n',
                encoding="utf-8",
            )
            (repo / "str_block_opreg.txt").write_text(
                'x = "/*"; Operation' + 'Region (/* ) */ EC0, EmbeddedControl, 0x00, 0x100) // */\n',
                encoding="utf-8",
            )
            errs = check_arch_docs.check_firmware_leak_guard(
                repo,
                tracked_files=["url_def.txt", "url_opreg.txt", "str_block_def.txt", "str_block_opreg.txt"],
            )
            self.assertTrue(any("DefinitionBlock" in e and "url_def.txt" in e for e in errs), errs)
            self.assertTrue(any("EmbeddedControl" in e and "url_opreg.txt" in e for e in errs), errs)
            self.assertTrue(any("DefinitionBlock" in e and "str_block_def.txt" in e for e in errs), errs)
            self.assertTrue(any("EmbeddedControl" in e and "str_block_opreg.txt" in e for e in errs), errs)

        # (b) < 64 KiB .ico and .icns with compressed PNG zTXt / iCCP / iTXt ACPI/ASL leak
        ihdr = struct.pack(">IIBBBBB", 1, 1, 8, 2, 0, 0, 0)
        idat = zlib.compress(b"\x00\x10\x20\x30", level=9)
        asl_secret = b"Definition" + b'Block ("dsdt.aml", "DSDT", 2, "OEM", "ID", 1) {}'
        ztxt_png = (
            b"\x89PNG\r\n\x1a\n"
            + _png_chunk(b"IHDR", ihdr)
            + _png_chunk(b"zTXt", b"note\x00\x00" + zlib.compress(asl_secret))
            + _png_chunk(b"IDAT", idat)
            + _png_chunk(b"IEND", b"")
        )
        iccp_png = (
            b"\x89PNG\r\n\x1a\n"
            + _png_chunk(b"IHDR", ihdr)
            + _png_chunk(b"iCCP", b"prof\x00\x00" + zlib.compress(asl_secret))
            + _png_chunk(b"IDAT", idat)
            + _png_chunk(b"IEND", b"")
        )
        itxt_png = (
            b"\x89PNG\r\n\x1a\n"
            + _png_chunk(b"IHDR", ihdr)
            + _png_chunk(b"iTXt", b"k\x00\x01\x00\x00\x00" + zlib.compress(asl_secret))
            + _png_chunk(b"IDAT", idat)
            + _png_chunk(b"IEND", b"")
        )
        ico_ztxt = (
            struct.pack("<HHH", 0, 1, 1)
            + struct.pack("<BBBBHHII", 1, 1, 0, 0, 1, 32, len(ztxt_png), 22)
            + ztxt_png
        )
        icns_iccp_entry = b"ic07" + struct.pack(">I", 8 + len(iccp_png)) + iccp_png
        icns_iccp = b"icns" + struct.pack(">I", 8 + len(icns_iccp_entry)) + icns_iccp_entry
        ico_itxt = (
            struct.pack("<HHH", 0, 1, 1)
            + struct.pack("<BBBBHHII", 1, 1, 0, 0, 1, 32, len(itxt_png), 22)
            + itxt_png
        )
        self.assertLess(len(ico_ztxt), check_arch_docs.LEAK_GUARD_MAX_BINARY_BYTES)
        self.assertLess(len(icns_iccp), check_arch_docs.LEAK_GUARD_MAX_BINARY_BYTES)
        self.assertLess(len(ico_itxt), check_arch_docs.LEAK_GUARD_MAX_BINARY_BYTES)
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            (repo / "icons").mkdir()
            (repo / "icons/leak_ztxt.ico").write_bytes(ico_ztxt)
            (repo / "icons/leak_iccp.icns").write_bytes(icns_iccp)
            (repo / "icons/leak_itxt.ico").write_bytes(ico_itxt)
            errs_ico = check_arch_docs.check_firmware_leak_guard(
                repo,
                tracked_files=["icons/leak_ztxt.ico", "icons/leak_iccp.icns", "icons/leak_itxt.ico"],
            )
            self.assertTrue(any("zTXt" in e and "leak_ztxt.ico" in e for e in errs_ico), errs_ico)
            self.assertTrue(any("iCCP" in e and "leak_iccp.icns" in e for e in errs_ico), errs_ico)
            self.assertTrue(any("iTXt" in e and "leak_itxt.ico" in e for e in errs_ico), errs_ico)

        # (c) JPEG repeated DRI / duplicate DNL / > 64 SOS segments
        dri_seg = b"\xff\xdd\x00\x04\x00\x10"
        dnl_seg = b"\xff\xdc\x00\x04\x00\x01"
        jpg_dri_spam = (
            b"\xff\xd8"
            + (dri_seg * (check_arch_docs.LEAK_GUARD_MAX_BINARY_BYTES // 4))
            + _jpeg_sof0(1, 1, 1)
            + _jpeg_sos(1)
            + b"\x11"
            + b"\xff\xd9"
        )
        self.assertFalse(check_arch_docs._is_valid_jpeg_structure(jpg_dri_spam))

        jpg_dup_dnl = (
            b"\xff\xd8"
            + _jpeg_sof0(1, 1, 1)
            + _jpeg_sos(1)
            + b"\x11"
            + dnl_seg
            + dnl_seg
            + b"\xff\xd9"
        )
        self.assertFalse(check_arch_docs._is_valid_jpeg_structure(jpg_dup_dnl))

        jpg_many_sos = (
            b"\xff\xd8"
            + _jpeg_sof0(1, 1, 1)
            + ((_jpeg_sos(1) + b"\x11") * 65)
            + b"\xff\xd9"
        )
        self.assertFalse(check_arch_docs._is_valid_jpeg_structure(jpg_many_sos))

        jpg_ok_progressive = (
            b"\xff\xd8"
            + dri_seg
            + _jpeg_sof0(1, 1, 1)
            + ((_jpeg_sos(1) + b"\x11") * 4)
            + dnl_seg
            + b"\xff\xd9"
        )
        self.assertTrue(check_arch_docs._is_valid_jpeg_structure(jpg_ok_progressive))

        # (d) WebP repeated 1x1 ANMF frames, missing VP8X/ANIM, and > 256 ANMF frames
        def wrap_webp(body: bytes) -> bytes:
            return b"RIFF" + struct.pack("<I", len(body)) + body

        vp8x_chunk = b"VP8X" + struct.pack("<I", 10) + b"\x02\x00\x00\x00\x00\x00\x00\x00\x00\x00"
        anim_chunk = b"ANIM" + struct.pack("<I", 6) + b"\x00" * 6
        vp8_1x1_4k = b"\x10\x00\x00\x9d\x01\x2a\x01\x00\x01\x00" + (b"\xaa" * 3990)
        anmf_4k_payload = (b"\x00" * 16) + b"VP8 " + struct.pack("<I", len(vp8_1x1_4k)) + vp8_1x1_4k
        anmf_4k_chunk = b"ANMF" + struct.pack("<I", len(anmf_4k_payload)) + anmf_4k_payload
        # 20 x 1x1 frames with 4000 bytes each => 80000 > max(4096, 20*4)
        self.assertFalse(
            check_arch_docs._is_valid_webp_structure(
                wrap_webp(b"WEBP" + vp8x_chunk + anim_chunk + (anmf_4k_chunk * 20))
            )
        )
        # Missing VP8X or ANIM before ANMF rejected
        tiny_vp8 = b"\x10\x00\x00\x9d\x01\x2a\x01\x00\x01\x00"
        anmf_tiny_payload = (b"\x00" * 16) + b"VP8 " + struct.pack("<I", len(tiny_vp8)) + tiny_vp8
        anmf_tiny_chunk = b"ANMF" + struct.pack("<I", len(anmf_tiny_payload)) + anmf_tiny_payload
        self.assertFalse(
            check_arch_docs._is_valid_webp_structure(wrap_webp(b"WEBP" + anim_chunk + anmf_tiny_chunk))
        )
        self.assertFalse(
            check_arch_docs._is_valid_webp_structure(wrap_webp(b"WEBP" + vp8x_chunk + anmf_tiny_chunk))
        )
        # > 256 ANMF frames rejected
        self.assertFalse(
            check_arch_docs._is_valid_webp_structure(
                wrap_webp(b"WEBP" + vp8x_chunk + anim_chunk + (anmf_tiny_chunk * 257))
            )
        )

        # (e) < 64 KiB PNG with zTXt (40 KiB decompressed) + tEXt (30 KiB) >= 64 KiB
        png_ztxt_plus_text = (
            b"\x89PNG\r\n\x1a\n"
            + _png_chunk(b"IHDR", ihdr)
            + _png_chunk(b"zTXt", b"z\x00\x00" + zlib.compress(b"A" * 40000))
            + _png_chunk(b"tEXt", b"t\x00" + (b"B" * 30000))
            + _png_chunk(b"IDAT", idat)
            + _png_chunk(b"IEND", b"")
        )
        self.assertLess(len(png_ztxt_plus_text), check_arch_docs.LEAK_GUARD_MAX_BINARY_BYTES)
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            (repo / "assets").mkdir()
            (repo / "assets/combo_meta.png").write_bytes(png_ztxt_plus_text)
            errs_png = check_arch_docs.check_firmware_leak_guard(
                repo, tracked_files=["assets/combo_meta.png"]
            )
            self.assertTrue(
                any("tEXt" in e and "exceeds" in e and "combo_meta.png" in e for e in errs_png),
                errs_png,
            )

        # (f) Broken symlink evidence/trust_anchors.json in design mode triggers error
        if os.name != "nt":
            with tempfile.TemporaryDirectory() as td:
                copy_root = Path(td) / "design_broken_ta"
                _copy_minimal_repo_fixture(copy_root, include_evidence=False)
                (copy_root / "evidence").mkdir()
                (copy_root / check_arch_docs.TRUST_ANCHORS_REL).symlink_to(
                    copy_root / "evidence" / "nonexistent_target.json"
                )
                errs_ta = check_arch_docs.check_repo_consistency(copy_root, mode="design")
                self.assertTrue(
                    any("trust anchors" in e and "does not resolve" in e for e in errs_ta),
                    errs_ta,
                )

        # (g) Design-mode verified requirement with evidence: missing .evidence.json suffix
        with tempfile.TemporaryDirectory() as td:
            copy_root = Path(td) / "design_bad_suffix"
            _copy_minimal_repo_fixture(copy_root)
            toml_path = copy_root / check_arch_docs.TRACEABILITY_REL
            toml_text = toml_path.read_text(encoding="utf-8")
            stand_block_old = 'id = "STAND.DRIVER"\n'
            self.assertIn(stand_block_old, toml_text)
            head, tail = toml_text.split(stand_block_old, 1)
            block, sep, rest = tail.partition("\n[[requirement]]")
            block = block.replace('status = "open"', 'status = "verified"', 1)
            block = block.replace('evidence_status = "required"', 'evidence_status = "verified"', 1)
            block = block.replace(
                "evidence:evidence/STAND.DRIVER.evidence.json",
                "evidence:evidence/STAND.DRIVER.json",
                1,
            )
            toml_path.write_text(head + stand_block_old + block + sep + rest, encoding="utf-8")
            errs_design_suffix = check_arch_docs.check_repo_consistency(copy_root, mode="design")
            self.assertTrue(
                any("must end with `.evidence.json`" in e for e in errs_design_suffix),
                errs_design_suffix,
            )

        # (h) check_release_evidence_gate rejects non-string / empty req["id"]
        bad_id_toml = {
            "requirement": [
                {
                    "id": 123,
                    "release": "1.2.0",
                    "status": "verified",
                    "evidence_status": "verified",
                    "evidence": ["evidence:evidence/x.evidence.json"],
                },
                {
                    "id": "   ",
                    "release": "1.2.0",
                    "status": "verified",
                    "evidence_status": "verified",
                    "evidence": ["evidence:evidence/y.evidence.json"],
                },
            ]
        }
        errs_bad_id = check_arch_docs.check_release_evidence_gate(bad_id_toml, "1.2.0")
        self.assertEqual(
            sum("missing non-empty string `id`" in e for e in errs_bad_id),
            2,
            errs_bad_id,
        )

        # (i) parse_versioned_manifests_count strips /* ... */ comments and rejects declared > 0 with 0 entries
        xtask_block = """
        const VERSIONED_MANIFESTS: [ManifestKind; 2] = [
            ManifestKind::Cargo,
            /* ManifestKind::CommentedOut, */
            ManifestKind::Pkgbuild,
        ];
        """
        self.assertEqual(check_arch_docs.parse_versioned_manifests_count(xtask_block), 2)
        xtask_all_commented = """
        const VERSIONED_MANIFESTS: [ManifestKind; 2] = [
            /* ManifestKind::Cargo,
               ManifestKind::Pkgbuild, */
        ];
        """
        with self.assertRaises(ValueError):
            check_arch_docs.parse_versioned_manifests_count(xtask_all_commented)


    def test_r9_cumulative_meta_budget_jpeg_rst_fill_asl_quotes_embedded_png_manifest_zero_and_jp2_csiz(self) -> None:
        # 1. [P0] Cumulative metadata_budget across multi-entry >= 64 KiB .ico and .icns (PNG, JP2, legacy masks)
        ihdr_1x1 = struct.pack(">IIBBBBB", 1, 1, 8, 2, 0, 0, 0)
        idat_1x1 = zlib.compress(b"\x00\x10\x20\x30", level=9)

        def make_png_with_text(text_len: int) -> bytes:
            return (
                b"\x89PNG\r\n\x1a\n"
                + _png_chunk(b"IHDR", ihdr_1x1)
                + _png_chunk(b"tEXt", b"k\x00" + (b"A" * text_len))
                + _png_chunk(b"IDAT", idat_1x1)
                + _png_chunk(b"IEND", b"")
            )

        png_40k = make_png_with_text(40000)
        self.assertTrue(check_arch_docs._is_valid_png_structure(png_40k))

        # Multi-entry >= 64 KiB ICO with two 40 KiB-metadata PNGs (80 KiB cumulative >= 64 KiB) rejected
        dir_end = 6 + 2 * 16
        ico_cum = (
            struct.pack("<HHH", 0, 1, 2)
            + struct.pack("<BBBBHHII", 1, 1, 0, 0, 1, 32, len(png_40k), dir_end)
            + struct.pack("<BBBBHHII", 1, 1, 0, 0, 1, 32, len(png_40k), dir_end + len(png_40k))
            + png_40k
            + png_40k
        )
        self.assertGreaterEqual(len(ico_cum), check_arch_docs.LEAK_GUARD_MAX_BINARY_BYTES)
        self.assertFalse(check_arch_docs._is_valid_ico_structure(ico_cum))

        # Multi-entry >= 64 KiB ICNS with two 40 KiB-metadata PNGs rejected
        e_png1 = b"ic07" + struct.pack(">I", 8 + len(png_40k)) + png_40k
        e_png2 = b"ic08" + struct.pack(">I", 8 + len(png_40k)) + png_40k
        icns_png_cum = b"icns" + struct.pack(">I", 8 + len(e_png1) + len(e_png2)) + e_png1 + e_png2
        self.assertGreaterEqual(len(icns_png_cum), check_arch_docs.LEAK_GUARD_MAX_BINARY_BYTES)
        self.assertFalse(check_arch_docs._is_valid_icns_structure(icns_png_cum))

        # Multi-entry >= 64 KiB ICNS with two 40 KiB-non-ihdr JP2s rejected
        jp2_sig = b"\x00\x00\x00\x0cjP  \r\n\x87\n"
        ftyp = struct.pack(">I", 20) + b"ftyp" + b"jp2 " + struct.pack(">I", 0) + b"jp2 "
        jp2_ihdr = struct.pack(">I", 22) + b"ihdr" + struct.pack(">IIHBBBB", 16, 16, 3, 7, 7, 0, 0)
        res_40k = struct.pack(">I", 8 + 40000) + b"res " + (b"\x00" * 40000)
        jp2h_40k = struct.pack(">I", 8 + len(jp2_ihdr) + len(res_40k)) + b"jp2h" + jp2_ihdr + res_40k
        cs_ok = _jp2_codestream(xsiz=16, ysiz=16, csiz=3)
        jp2c_ok = struct.pack(">I", 8 + len(cs_ok)) + b"jp2c" + cs_ok
        jp2_40k = jp2_sig + ftyp + jp2h_40k + jp2c_ok
        self.assertTrue(check_arch_docs._is_valid_jp2_structure(jp2_40k))
        e_jp2_1 = b"ic07" + struct.pack(">I", 8 + len(jp2_40k)) + jp2_40k
        e_jp2_2 = b"ic08" + struct.pack(">I", 8 + len(jp2_40k)) + jp2_40k
        icns_jp2_cum = b"icns" + struct.pack(">I", 8 + len(e_jp2_1) + len(e_jp2_2)) + e_jp2_1 + e_jp2_2
        self.assertGreaterEqual(len(icns_jp2_cum), check_arch_docs.LEAK_GUARD_MAX_BINARY_BYTES)
        self.assertFalse(check_arch_docs._is_valid_icns_structure(icns_jp2_cum))

        # Multi-entry >= 64 KiB ICNS combining 50 KiB PNG metadata + 16 KiB t8mk legacy mask rejected in both orders
        png_50k = make_png_with_text(50000)
        e_png50 = b"ic09" + struct.pack(">I", 8 + len(png_50k)) + png_50k
        e_mask16 = b"t8mk" + struct.pack(">I", 8 + 16384) + (b"\x00" * 16384)
        icns_png_then_mask = b"icns" + struct.pack(">I", 8 + len(e_png50) + len(e_mask16)) + e_png50 + e_mask16
        icns_mask_then_png = b"icns" + struct.pack(">I", 8 + len(e_mask16) + len(e_png50)) + e_mask16 + e_png50
        self.assertGreaterEqual(len(icns_png_then_mask), check_arch_docs.LEAK_GUARD_MAX_BINARY_BYTES)
        self.assertFalse(check_arch_docs._is_valid_icns_structure(icns_png_then_mask))
        self.assertFalse(check_arch_docs._is_valid_icns_structure(icns_mask_then_png))

        # 2. [P1] External JPEG RST0..RST7 and unbounded 0xFF fill bytes rejected; in-scan RST & small fill pass
        jpg_ext_rst_before = b"\xff\xd8\xff\xd0" + _jpeg_sof0(1, 1, 1) + _jpeg_sos(1) + b"\x11\xff\xd9"
        jpg_ext_rst_after_dnl = (
            b"\xff\xd8" + _jpeg_sof0(1, 1, 1) + _jpeg_sos(1) + b"\x11\xff\xdc\x00\x04\x00\x01\xff\xd7\xff\xd9"
        )
        self.assertFalse(check_arch_docs._is_valid_jpeg_structure(jpg_ext_rst_before))
        self.assertFalse(check_arch_docs._is_valid_jpeg_structure(jpg_ext_rst_after_dnl))
        jpg_in_scan_rst = b"\xff\xd8" + _jpeg_sof0(1, 1, 1) + _jpeg_sos(1) + b"\x11\xff\xd0\x22\xff\xd9"
        self.assertTrue(check_arch_docs._is_valid_jpeg_structure(jpg_in_scan_rst))

        jpg_ff_spam = (
            b"\xff\xd8"
            + (b"\xff" * check_arch_docs.LEAK_GUARD_MAX_BINARY_BYTES)
            + _jpeg_sof0(1, 1, 1)
            + _jpeg_sos(1)
            + b"\x11\xff\xd9"
        )
        self.assertFalse(check_arch_docs._is_valid_jpeg_structure(jpg_ff_spam))
        jpg_small_fill = b"\xff\xd8\xff\xff\xff" + _jpeg_sof0(1, 1, 1) + _jpeg_sos(1) + b"\x11\xff\xd9"
        self.assertTrue(check_arch_docs._is_valid_jpeg_structure(jpg_small_fill))

        # 3. [P1] Unpaired " and '"' before commented ASL detected
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            (repo / "unpaired_quote_def.txt").write_text(
                'unmatched = "\nDefinition' + 'Block /* obf */ ("dsdt.aml", "DSDT", 2, "OEM", "ID", 1) {}\n',
                encoding="utf-8",
            )
            (repo / "unpaired_quote_ec.txt").write_text(
                'unmatched = "\nOperation' + 'Region (/* ) */ EC0, EmbeddedControl, 0x00, 0x100)\n',
                encoding="utf-8",
            )
            (repo / "char_quote_def.txt").write_text(
                'c = \'"\'; Definition' + 'Block /* obf */ ("dsdt.aml", "DSDT", 2, "OEM", "ID", 1) {}\n',
                encoding="utf-8",
            )
            (repo / "char_quote_ec.txt").write_text(
                'c = \'"\'; Operation' + 'Region (/* ) */ EC0, EmbeddedControl, 0x00, 0x100)\n',
                encoding="utf-8",
            )
            errs_q = check_arch_docs.check_firmware_leak_guard(
                repo,
                tracked_files=[
                    "unpaired_quote_def.txt",
                    "unpaired_quote_ec.txt",
                    "char_quote_def.txt",
                    "char_quote_ec.txt",
                ],
            )
            self.assertTrue(any("DefinitionBlock" in e and "unpaired_quote_def.txt" in e for e in errs_q), errs_q)
            self.assertTrue(any("EmbeddedControl" in e and "unpaired_quote_ec.txt" in e for e in errs_q), errs_q)
            self.assertTrue(any("DefinitionBlock" in e and "char_quote_def.txt" in e for e in errs_q), errs_q)
            self.assertTrue(any("EmbeddedControl" in e and "char_quote_ec.txt" in e for e in errs_q), errs_q)

        # 4. [P2] Embedded PNG zTXt ASL leak inside >= 64 KiB .jpg and .webp detected
        asl_secret = b"Definition" + b'Block ("dsdt.aml", "DSDT", 2, "OEM", "ID", 1) {}'
        ztxt_png = (
            b"\x89PNG\r\n\x1a\n"
            + _png_chunk(b"IHDR", ihdr_1x1)
            + _png_chunk(b"zTXt", b"note\x00\x00" + zlib.compress(asl_secret))
            + _png_chunk(b"IDAT", idat_1x1)
            + _png_chunk(b"IEND", b"")
        )
        # Valid >= 64 KiB JPEG (256x256) with embedded PNG inside APP1 segment
        app1_png = b"\xff\xe1" + struct.pack(">H", 2 + len(ztxt_png)) + ztxt_png
        big_jpg = (
            b"\xff\xd8"
            + app1_png
            + _jpeg_sof0(height=256, width=256, nf=1)
            + _jpeg_sos(ns=1)
            + (b"\x11" * 70000)
            + b"\xff\xd9"
        )
        self.assertGreaterEqual(len(big_jpg), check_arch_docs.LEAK_GUARD_MAX_BINARY_BYTES)
        self.assertTrue(check_arch_docs._is_valid_jpeg_structure(big_jpg, check_acpi=False))

        # Valid >= 64 KiB WebP (256x256 VP8) with embedded PNG inside EXIF chunk
        exif_payload = ztxt_png + (b"\x00" if len(ztxt_png) & 1 else b"")
        exif_chunk = b"EXIF" + struct.pack("<I", len(ztxt_png)) + exif_payload
        vp8_256 = b"\x10\x00\x00\x9d\x01\x2a" + struct.pack("<HH", 256, 256) + (b"\x22" * 70000)
        vp8_chunk = b"VP8 " + struct.pack("<I", len(vp8_256)) + vp8_256
        webp_body = b"WEBP" + exif_chunk + vp8_chunk
        big_webp = b"RIFF" + struct.pack("<I", len(webp_body)) + webp_body
        self.assertGreaterEqual(len(big_webp), check_arch_docs.LEAK_GUARD_MAX_BINARY_BYTES)
        self.assertTrue(check_arch_docs._is_valid_webp_structure(big_webp, check_acpi=False))

        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            (repo / "assets").mkdir()
            (repo / "assets/big_embed.jpg").write_bytes(big_jpg)
            (repo / "assets/big_embed.webp").write_bytes(big_webp)
            errs_embed = check_arch_docs.check_firmware_leak_guard(
                repo, tracked_files=["assets/big_embed.jpg", "assets/big_embed.webp"]
            )
            self.assertTrue(any("zTXt" in e and "big_embed.jpg" in e for e in errs_embed), errs_embed)
            self.assertTrue(any("zTXt" in e and "big_embed.webp" in e for e in errs_embed), errs_embed)

        # 5. [P3] declared == 0 in parse_versioned_manifests_count raises ValueError
        xtask_zero = """
        const VERSIONED_MANIFESTS: [ManifestKind; 0] = [];
        """
        with self.assertRaises(ValueError):
            check_arch_docs.parse_versioned_manifests_count(xtask_zero)

        # 6. [P3] JP2 ihdr_nc != siz_csiz rejected; matching ihdr_nc == siz_csiz accepted
        jp2h_nc3 = struct.pack(">I", 8 + len(jp2_ihdr)) + b"jp2h" + jp2_ihdr
        self.assertTrue(check_arch_docs._is_valid_jp2_structure(jp2_sig + ftyp + jp2h_nc3 + jp2c_ok))
        for bad_csiz in (1, 4):
            bad_cs = _jp2_codestream(xsiz=16, ysiz=16, csiz=bad_csiz)
            bad_jp2c = struct.pack(">I", 8 + len(bad_cs)) + b"jp2c" + bad_cs
            self.assertFalse(check_arch_docs._is_valid_jp2_structure(jp2_sig + ftyp + jp2h_nc3 + bad_jp2c))


    def test_r10_r6_asl_paired_single_quotes_embedded_png_in_large_images_and_design_evidence_guards(self) -> None:
        # (a) Paired single quotes around commented ASL must not suppress comment stripping
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            (repo / "paired_squote_def.txt").write_text(
                "It's a Definition" + 'Block /* obf */ ("dsdt.aml", "DSDT", 2, "OEM", "ID", 1) {} ' + "isn't it\n",
                encoding="utf-8",
            )
            (repo / "paired_squote_ec.txt").write_text(
                "It's an Operation" + "Region (/* ) */ EC0, EmbeddedControl, 0x00, 0x100) isn't it\n",
                encoding="utf-8",
            )
            errs_sq = check_arch_docs.check_firmware_leak_guard(
                repo,
                tracked_files=["paired_squote_def.txt", "paired_squote_ec.txt"],
            )
            self.assertTrue(
                any("DefinitionBlock" in e and "paired_squote_def.txt" in e for e in errs_sq),
                errs_sq,
            )
            self.assertTrue(
                any("EmbeddedControl" in e and "paired_squote_ec.txt" in e for e in errs_sq),
                errs_sq,
            )

        # (b) Embedded PNG with zTXt / iCCP / compressed iTXt inside >= 64 KiB .png, .ico, and .icns
        ihdr_1x1 = struct.pack(">IIBBBBB", 1, 1, 8, 2, 0, 0, 0)
        idat_1x1 = zlib.compress(b"\x00\x10\x20\x30", level=9)
        asl_secret = b"Definition" + b'Block ("dsdt.aml", "DSDT", 2, "OEM", "ID", 1) {}'

        def make_embed_png(chunk_type: bytes, payload: bytes) -> bytes:
            return (
                b"\x89PNG\r\n\x1a\n"
                + _png_chunk(b"IHDR", ihdr_1x1)
                + _png_chunk(chunk_type, payload)
                + _png_chunk(b"IDAT", idat_1x1)
                + _png_chunk(b"IEND", b"")
            )

        ztxt_png = make_embed_png(b"zTXt", b"note\x00\x00" + zlib.compress(asl_secret))
        iccp_png = make_embed_png(b"iCCP", b"sRGB\x00\x00" + zlib.compress(asl_secret))
        itxt_png = make_embed_png(b"iTXt", b"note\x00\x01\x00en\x00\x00" + zlib.compress(asl_secret))

        # Build a valid >= 64 KiB outer PNG (256x256 RGB with level-0 stored IDAT) carrying an embedded PNG in tEXt
        ihdr_256 = struct.pack(">IIBBBBB", 256, 256, 8, 2, 0, 0, 0)
        raw_256 = (b"\x00" + (b"\x11\x22\x33" * 256)) * 256
        idat_256 = zlib.compress(raw_256, level=0)

        def make_big_outer_png(embedded: bytes) -> bytes:
            return (
                b"\x89PNG\r\n\x1a\n"
                + _png_chunk(b"IHDR", ihdr_256)
                + _png_chunk(b"tEXt", b"embed\x00" + embedded)
                + _png_chunk(b"IDAT", idat_256)
                + _png_chunk(b"IEND", b"")
            )

        big_png = make_big_outer_png(ztxt_png)
        self.assertGreaterEqual(len(big_png), check_arch_docs.LEAK_GUARD_MAX_BINARY_BYTES)
        self.assertTrue(check_arch_docs._is_valid_png_structure(big_png, check_acpi=False))

        outer_for_ico = make_big_outer_png(iccp_png)
        big_ico = (
            struct.pack("<HHH", 0, 1, 1)
            + struct.pack("<BBBBHHII", 0, 0, 0, 0, 1, 32, len(outer_for_ico), 22)
            + outer_for_ico
        )
        self.assertGreaterEqual(len(big_ico), check_arch_docs.LEAK_GUARD_MAX_BINARY_BYTES)
        self.assertTrue(check_arch_docs._is_valid_ico_structure(big_ico, check_acpi=False))

        outer_for_icns = make_big_outer_png(itxt_png)
        ic08_entry = b"ic08" + struct.pack(">I", 8 + len(outer_for_icns)) + outer_for_icns
        big_icns = b"icns" + struct.pack(">I", 8 + len(ic08_entry)) + ic08_entry
        self.assertGreaterEqual(len(big_icns), check_arch_docs.LEAK_GUARD_MAX_BINARY_BYTES)
        self.assertTrue(check_arch_docs._is_valid_icns_structure(big_icns, check_acpi=False))

        # Also verify start_offset scanning handles repeated PNG signatures without slicing
        repeated_sigs = (b"\x89PNG\r\n\x1a\n" * 512) + ztxt_png
        self.assertIsNotNone(
            check_arch_docs._scan_png_compressed_metadata_for_leaks(
                repeated_sigs, start_offset=512 * 8
            )
        )

        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            (repo / "assets").mkdir()
            (repo / "assets/big_embed.png").write_bytes(big_png)
            (repo / "assets/big_embed.ico").write_bytes(big_ico)
            (repo / "assets/big_embed.icns").write_bytes(big_icns)
            errs_big = check_arch_docs.check_firmware_leak_guard(
                repo,
                tracked_files=[
                    "assets/big_embed.png",
                    "assets/big_embed.ico",
                    "assets/big_embed.icns",
                ],
            )
            self.assertTrue(any("zTXt" in e and "big_embed.png" in e for e in errs_big), errs_big)
            self.assertTrue(any("iCCP" in e and "big_embed.ico" in e for e in errs_big), errs_big)
            self.assertTrue(any("iTXt" in e and "big_embed.icns" in e for e in errs_big), errs_big)

        # (c) mode="design" with deleted evidence/trust_anchors.json while .evidence.json is referenced
        with tempfile.TemporaryDirectory() as td:
            copy_root = Path(td) / "design_missing_ta"
            _copy_minimal_repo_fixture(copy_root)
            (copy_root / check_arch_docs.TRUST_ANCHORS_REL).unlink()
            errs_missing_ta = check_arch_docs.check_repo_consistency(copy_root, mode="design")
            self.assertTrue(
                any("missing trust anchors" in e for e in errs_missing_ta),
                errs_missing_ta,
            )

        # (d) mode="design" verified requirement with non-.evidence.json path without evidence: prefix
        with tempfile.TemporaryDirectory() as td:
            copy_root = Path(td) / "design_bad_suffix_no_prefix"
            _copy_minimal_repo_fixture(copy_root)
            toml_path = copy_root / check_arch_docs.TRACEABILITY_REL
            toml_text = toml_path.read_text(encoding="utf-8")
            stand_block_old = 'id = "STAND.DRIVER"\n'
            self.assertIn(stand_block_old, toml_text)
            head, tail = toml_text.split(stand_block_old, 1)
            block, sep, rest = tail.partition("\n[[requirement]]")
            block = block.replace('status = "open"', 'status = "verified"', 1)
            block = block.replace('evidence_status = "required"', 'evidence_status = "verified"', 1)
            block = block.replace(
                "evidence:evidence/STAND.DRIVER.evidence.json",
                "evidence/STAND.DRIVER.json",
                1,
            )
            toml_path.write_text(head + stand_block_old + block + sep + rest, encoding="utf-8")
            errs_no_prefix = check_arch_docs.check_repo_consistency(copy_root, mode="design")
            self.assertTrue(
                any("must end with `.evidence.json`" in e and "STAND.DRIVER" in e for e in errs_no_prefix),
                errs_no_prefix,
            )


    def test_round11_audit_regressions(self) -> None:
        """Round 11 audit regressions:
        (1) mode="design" verified requirement rejects missing, non-list, empty, non-string, or blank evidence;
        (2) outer >= 64 KiB PNG and embedded PNG share a single cumulative LEAK_GUARD_MAX_BINARY_BYTES metadata budget;
        (3) _read_utf8_text catches (OSError, UnicodeDecodeError) and check_repo_consistency reports diagnostic errors;
        (4) _normalize_asl_bytes secondary /* ... */ strip defeats unpaired-quote suppression;
        (5) duplicate ## Cxx headings in ARCHITECTURE_CONTRACTS.md and ## G-* headings in FINAL_ROADMAP.md are reported.
        """
        # (1) Design-mode verified requirement with empty / non-list / non-string / blank evidence
        evidence_mutations = (
            ("empty_list", 'evidence = ["evidence:evidence/STAND.DRIVER.evidence.json"]', "evidence = []", "non-empty `evidence` list"),
            ("non_list", 'evidence = ["evidence:evidence/STAND.DRIVER.evidence.json"]', 'evidence = "evidence/STAND.DRIVER.evidence.json"', "non-empty `evidence` list"),
            ("missing_key", 'evidence = ["evidence:evidence/STAND.DRIVER.evidence.json"]', "", "non-empty `evidence` list"),
            ("blank_entry", 'evidence = ["evidence:evidence/STAND.DRIVER.evidence.json"]', 'evidence = ["   "]', "non-empty strings"),
            ("non_string_entry", 'evidence = ["evidence:evidence/STAND.DRIVER.evidence.json"]', "evidence = [123]", "non-empty strings"),
        )
        for case_name, old_ev, new_ev, expected_substr in evidence_mutations:
            with self.subTest(design_evidence=case_name), tempfile.TemporaryDirectory() as td:
                copy_root = Path(td) / f"design_{case_name}"
                _copy_minimal_repo_fixture(copy_root)
                toml_path = copy_root / check_arch_docs.TRACEABILITY_REL
                toml_text = toml_path.read_text(encoding="utf-8")
                stand_block_old = 'id = "STAND.DRIVER"\n'
                self.assertIn(stand_block_old, toml_text)
                head, tail = toml_text.split(stand_block_old, 1)
                block, sep, rest = tail.partition("\n[[requirement]]")
                self.assertIn(old_ev, block)
                block = block.replace('status = "open"', 'status = "verified"', 1)
                block = block.replace('evidence_status = "required"', 'evidence_status = "verified"', 1)
                block = block.replace(old_ev, new_ev, 1)
                toml_path.write_text(head + stand_block_old + block + sep + rest, encoding="utf-8")
                errs = check_arch_docs.check_repo_consistency(copy_root, mode="design")
                self.assertTrue(
                    any(
                        "Design evidence check" in e and "STAND.DRIVER" in e and expected_substr in e
                        for e in errs
                    ),
                    (case_name, errs),
                )

        # (2) Outer >= 64 KiB PNG + embedded PNG share cumulative LEAK_GUARD_MAX_BINARY_BYTES metadata budget
        ihdr_1x1 = struct.pack(">IIBBBBB", 1, 1, 8, 2, 0, 0, 0)
        idat_1x1 = zlib.compress(b"\x00\x10\x20\x30", level=9)
        inner_png = (
            b"\x89PNG\r\n\x1a\n"
            + _png_chunk(b"IHDR", ihdr_1x1)
            + _png_chunk(b"zTXt", b"note\x00\x00" + zlib.compress(b"A" * (40 * 1024)))
            + _png_chunk(b"IDAT", idat_1x1)
            + _png_chunk(b"IEND", b"")
        )
        ihdr_256 = struct.pack(">IIBBBBB", 256, 256, 8, 2, 0, 0, 0)
        raw_256 = (b"\x00" + (b"\x11\x22\x33" * 256)) * 256
        idat_256 = zlib.compress(raw_256, level=0)
        outer_png = (
            b"\x89PNG\r\n\x1a\n"
            + _png_chunk(b"IHDR", ihdr_256)
            + _png_chunk(b"tEXt", b"pad\x00" + (b"B" * (30 * 1024)))
            + _png_chunk(b"tEXt", b"embed\x00" + inner_png)
            + _png_chunk(b"IDAT", idat_256)
            + _png_chunk(b"IEND", b"")
        )
        self.assertGreaterEqual(len(outer_png), check_arch_docs.LEAK_GUARD_MAX_BINARY_BYTES)
        # Outer PNG alone is valid (< 64 KiB metadata) and inner PNG alone is < 64 KiB metadata
        self.assertTrue(check_arch_docs._is_valid_png_structure(outer_png, check_acpi=False))
        self.assertIsNone(check_arch_docs._scan_png_compressed_metadata_for_leaks(inner_png))
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            (repo / "assets").mkdir()
            (repo / "assets/shared_budget.png").write_bytes(outer_png)
            errs_png = check_arch_docs.check_firmware_leak_guard(
                repo,
                tracked_files=["assets/shared_budget.png"],
            )
            self.assertTrue(
                any("shared_budget.png" in e and "metadata" in e for e in errs_png),
                errs_png,
            )

        # (3) _read_utf8_text handles OSError and UnicodeDecodeError gracefully in check_repo_consistency
        with tempfile.TemporaryDirectory() as td:
            helper_errs: list[str] = []
            self.assertIsNone(
                check_arch_docs._read_utf8_text(Path(td) / "missing.md", "missing.md", helper_errs)
            )
            self.assertTrue(any("missing.md" in e for e in helper_errs), helper_errs)

            copy_root = Path(td) / "bad_utf8_repo"
            _copy_minimal_repo_fixture(copy_root)
            (copy_root / check_arch_docs.PLAN_REL).write_bytes(b"\xff\xfe\xfd")
            (copy_root / check_arch_docs.CONTRACTS_REL).write_bytes(b"\xff\xfe\xfd")
            (copy_root / "README.md").write_bytes(b"\xff\xfe\xfd")
            errs_utf8 = check_arch_docs.check_repo_consistency(copy_root, mode="design")
            self.assertTrue(
                any("Failed to read UTF-8 text" in e and check_arch_docs.PLAN_REL in e for e in errs_utf8),
                errs_utf8,
            )
            self.assertTrue(
                any("Failed to read UTF-8 text" in e and check_arch_docs.CONTRACTS_REL in e for e in errs_utf8),
                errs_utf8,
            )
            self.assertTrue(
                any("Failed to read UTF-8 text" in e and "README.md" in e for e in errs_utf8),
                errs_utf8,
            )

        # (4) _normalize_asl_bytes secondary block-comment strip defeats unpaired-quote suppression
        unpaired_def = b'"unpaired ' + b"Definition" + b'Block/*comment*/("dsdt.aml", 2, "OEM", "TBL", 1)\n'
        unpaired_ec = b'"unpaired ' + b"Operation" + b'Region/*comment*/(EC0, EmbeddedControl, 0x00, 0xFF)\n'
        cleanroom_mixed = (
            b"Operation" + b"Region (EC0, EmbeddedControl, 0x00, 0xFF)\n"
            + unpaired_def
        )
        self.assertTrue(
            check_arch_docs._has_asl_definition_block(*check_arch_docs._normalize_asl_bytes(unpaired_def))
        )
        self.assertTrue(
            check_arch_docs._has_asl_operation_region_ec(*check_arch_docs._normalize_asl_bytes(unpaired_ec))
        )
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            (repo / "unpaired_def.txt").write_bytes(unpaired_def)
            (repo / "unpaired_ec.txt").write_bytes(unpaired_ec)
            (repo / "tools/cleanroom-stubs").mkdir(parents=True)
            (repo / "tools/cleanroom-stubs/mixed.dsl").write_bytes(cleanroom_mixed)
            errs_asl = check_arch_docs.check_firmware_leak_guard(
                repo,
                tracked_files=[
                    "unpaired_def.txt",
                    "unpaired_ec.txt",
                    "tools/cleanroom-stubs/mixed.dsl",
                ],
            )
            self.assertTrue(
                any("DefinitionBlock" in e and "unpaired_def.txt" in e for e in errs_asl),
                errs_asl,
            )
            self.assertTrue(
                any("EmbeddedControl" in e and "unpaired_ec.txt" in e for e in errs_asl),
                errs_asl,
            )
            self.assertTrue(
                any("DefinitionBlock" in e and "tools/cleanroom-stubs/mixed.dsl" in e for e in errs_asl),
                errs_asl,
            )

        # (5) Duplicate ## Cxx headings in ARCHITECTURE_CONTRACTS.md and ## G-* headings in FINAL_ROADMAP.md
        with tempfile.TemporaryDirectory() as td:
            copy_root = Path(td) / "dup_headings"
            _copy_minimal_repo_fixture(copy_root)
            contracts_path = copy_root / check_arch_docs.CONTRACTS_REL
            contracts_path.write_text(
                contracts_path.read_text(encoding="utf-8") + "\n## C01 Duplicate Contract\n",
                encoding="utf-8",
            )
            roadmap_path = copy_root / check_arch_docs.ROADMAP_REL
            first_gate = sorted(self._LIVE_GATES)[0]
            roadmap_path.write_text(
                roadmap_path.read_text(encoding="utf-8") + f"\n## {first_gate}\n",
                encoding="utf-8",
            )
            errs_dup = check_arch_docs.check_repo_consistency(copy_root, mode="design")
            self.assertTrue(
                any("duplicate contract heading" in e and "C01" in e for e in errs_dup),
                errs_dup,
            )
            self.assertTrue(
                any("duplicate roadmap gate heading" in e and first_gate in e for e in errs_dup),
                errs_dup,
            )


    def test_round12_audit_regressions(self) -> None:
        """Round 12 audit regressions:
        (1) Cross-container JPEG/WebP/ICO/ICNS + embedded PNG share a single LEAK_GUARD_MAX_BINARY_BYTES metadata cap;
        (2) _normalize_asl_bytes secondary fallback strips // line comments even after an unpaired quote;
        (3) mode="design" rejects malformed `evidence:` entries on unverified requirements;
        (4) Negative tests for < 13 contracts, < 20 roadmap gates, and missing/contradictory v1.1 ADR docs;
        (5) main() safely prints stderr diagnostics containing lone surrogates via backslashreplace.
        """
        # (1) Shared outer-container + embedded-PNG metadata budget
        ihdr_1x1 = struct.pack(">IIBBBBB", 1, 1, 8, 2, 0, 0, 0)
        idat_1x1 = zlib.compress(b"\x00\x10\x20\x30", level=9)
        inner_png = (
            b"\x89PNG\r\n\x1a\n"
            + _png_chunk(b"IHDR", ihdr_1x1)
            + _png_chunk(b"zTXt", b"note\x00\x00" + zlib.compress(b"A" * (40 * 1024)))
            + _png_chunk(b"IDAT", idat_1x1)
            + _png_chunk(b"IEND", b"")
        )
        self.assertIsNone(check_arch_docs._scan_png_compressed_metadata_for_leaks(inner_png))

        # (1a) JPEG with ~30 KiB COM metadata + embedded PNG (40 KiB zTXt) + valid scan data >= 64 KiB
        com_payload = (b"J" * (30 * 1024)) + inner_png
        com_seg = b"\xff\xfe" + struct.pack(">H", len(com_payload) + 2) + com_payload
        jpeg_data = (
            b"\xff\xd8"
            + com_seg
            + _jpeg_sof0(height=256, width=256, nf=1)
            + _jpeg_sos(ns=1)
            + (b"\x11" * (40 * 1024))
            + b"\xff\xd9"
        )
        self.assertGreaterEqual(len(jpeg_data), check_arch_docs.LEAK_GUARD_MAX_BINARY_BYTES)
        jpeg_budget = [0]
        self.assertTrue(
            check_arch_docs._is_valid_jpeg_structure(jpeg_data, check_acpi=False, metadata_budget=jpeg_budget)
        )
        self.assertGreaterEqual(jpeg_budget[0], 30 * 1024)

        # (1b) WebP with ~30 KiB EXIF metadata + embedded PNG (40 KiB zTXt) + valid VP8 bitstream >= 64 KiB
        exif_payload = (b"W" * (30 * 1024)) + inner_png
        exif_pad = b"\x00" if (len(exif_payload) & 1) else b""
        exif_chunk = b"EXIF" + struct.pack("<I", len(exif_payload)) + exif_payload + exif_pad
        vp8_payload = b"\x00\x00\x00\x9d\x01\x2a" + struct.pack("<HH", 256, 256) + (b"\x22" * (40 * 1024))
        vp8_pad = b"\x00" if (len(vp8_payload) & 1) else b""
        vp8_chunk = b"VP8 " + struct.pack("<I", len(vp8_payload)) + vp8_payload + vp8_pad
        webp_body = b"WEBP" + exif_chunk + vp8_chunk
        webp_data = b"RIFF" + struct.pack("<I", len(webp_body)) + webp_body
        self.assertGreaterEqual(len(webp_data), check_arch_docs.LEAK_GUARD_MAX_BINARY_BYTES)
        webp_budget = [0]
        self.assertTrue(
            check_arch_docs._is_valid_webp_structure(webp_data, check_acpi=False, metadata_budget=webp_budget)
        )
        self.assertGreaterEqual(webp_budget[0], 30 * 1024)

        # (1c) ICO with valid PNG entry (30 KiB tEXt) + valid 128x128 32bpp DIB entry embedding inner_png
        ico_png = (
            b"\x89PNG\r\n\x1a\n"
            + _png_chunk(b"IHDR", ihdr_1x1)
            + _png_chunk(b"tEXt", b"k\x00" + (b"I" * (30 * 1024)))
            + _png_chunk(b"IDAT", idat_1x1)
            + _png_chunk(b"IEND", b"")
        )
        dib_w, dib_h = 128, 128
        dib_hdr = struct.pack("<IiiHHIIiiII", 40, dib_w, dib_h * 2, 1, 32, 0, 0, 0, 0, 0, 0)
        xor_size = dib_w * dib_h * 4
        and_size = ((dib_w + 31) // 32) * 4 * dib_h
        dib_pixels = inner_png + (b"\x00" * (xor_size - len(inner_png))) + (b"\x00" * and_size)
        ico_dib = dib_hdr + dib_pixels
        dir_end = 6 + 2 * 16
        ico_entry1 = struct.pack("<BBBBHHII", 1, 1, 0, 0, 1, 32, len(ico_png), dir_end)
        ico_entry2 = struct.pack("<BBBBHHII", dib_w, dib_h, 0, 0, 1, 32, len(ico_dib), dir_end + len(ico_png))
        ico_data = b"\x00\x00\x01\x00" + struct.pack("<H", 2) + ico_entry1 + ico_entry2 + ico_png + ico_dib
        self.assertGreaterEqual(len(ico_data), check_arch_docs.LEAK_GUARD_MAX_BINARY_BYTES)
        ico_budget = [0]
        self.assertTrue(
            check_arch_docs._is_valid_ico_structure(ico_data, check_acpi=False, metadata_budget=ico_budget)
        )
        self.assertGreaterEqual(ico_budget[0], 30 * 1024)

        # (1d) ICNS with 32 KiB ih32 legacy element (embedding inner_png) + valid 256x256 ic07 PNG >= 64 KiB
        ih32_payload = inner_png + (b"\x33" * (32 * 1024 - len(inner_png)))
        ih32_elem = b"ih32" + struct.pack(">I", 8 + len(ih32_payload)) + ih32_payload
        ic07_png = _make_valid_png(128, 128, compress_level=0)
        ic07_elem = b"ic07" + struct.pack(">I", 8 + len(ic07_png)) + ic07_png
        icns_body = ih32_elem + ic07_elem
        icns_data = b"icns" + struct.pack(">I", 8 + len(icns_body)) + icns_body
        self.assertGreaterEqual(len(icns_data), check_arch_docs.LEAK_GUARD_MAX_BINARY_BYTES)
        icns_budget = [0]
        self.assertTrue(
            check_arch_docs._is_valid_icns_structure(icns_data, check_acpi=False, metadata_budget=icns_budget)
        )
        self.assertGreaterEqual(icns_budget[0], 32 * 1024)

        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            (repo / "assets").mkdir()
            cases = (
                ("assets/cross.jpg", jpeg_data),
                ("assets/cross.webp", webp_data),
                ("assets/cross.ico", ico_data),
                ("assets/cross.icns", icns_data),
            )
            for rel, blob in cases:
                (repo / rel).write_bytes(blob)
            errs_cross = check_arch_docs.check_firmware_leak_guard(
                repo,
                tracked_files=[rel for rel, _ in cases],
            )
            for rel, _ in cases:
                self.assertTrue(
                    any(rel in e and "metadata" in e for e in errs_cross),
                    (rel, errs_cross),
                )

        # (2) _normalize_asl_bytes secondary fallback strips // comments even after unpaired quote
        unpaired_line_def = (
            b'"unpaired ' + b"Definition" + b'Block // comment "\n("dsdt.aml", 2, "OEM", "TBL", 1)\n'
        )
        unpaired_line_ec = (
            b'"unpaired ' + b"Operation" + b'Region // comment "\n(EC0, EmbeddedControl, 0x00, 0xFF)\n'
        )
        self.assertTrue(
            check_arch_docs._has_asl_definition_block(*check_arch_docs._normalize_asl_bytes(unpaired_line_def))
        )
        self.assertTrue(
            check_arch_docs._has_asl_operation_region_ec(*check_arch_docs._normalize_asl_bytes(unpaired_line_ec))
        )
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            (repo / "unpaired_line_def.txt").write_bytes(unpaired_line_def)
            (repo / "unpaired_line_ec.txt").write_bytes(unpaired_line_ec)
            errs_line = check_arch_docs.check_firmware_leak_guard(
                repo,
                tracked_files=["unpaired_line_def.txt", "unpaired_line_ec.txt"],
            )
            self.assertTrue(
                any("DefinitionBlock" in e and "unpaired_line_def.txt" in e for e in errs_line),
                errs_line,
            )
            self.assertTrue(
                any("EmbeddedControl" in e and "unpaired_line_ec.txt" in e for e in errs_line),
                errs_line,
            )

        # (3) mode="design" rejects malformed `evidence:` entry on an UNVERIFIED requirement
        with tempfile.TemporaryDirectory() as td:
            copy_root = Path(td) / "design_unverified_bad_ev"
            _copy_minimal_repo_fixture(copy_root)
            # Baseline minimal fixture (including copied evidence/) passes design mode
            self.assertEqual(check_arch_docs.check_repo_consistency(copy_root, mode="design"), [])
            toml_path = copy_root / check_arch_docs.TRACEABILITY_REL
            toml_text = toml_path.read_text(encoding="utf-8")
            stand_block_old = 'id = "STAND.DRIVER"\n'
            self.assertIn(stand_block_old, toml_text)
            head, tail = toml_text.split(stand_block_old, 1)
            block, sep, rest = tail.partition("\n[[requirement]]")
            block = block.replace('\nevidence_status = "verified"', '\nevidence_status = "required"', 1)
            block = block.replace('\nstatus = "verified"', '\nstatus = "open"', 1)
            self.assertIn('status = "open"', block)
            self.assertIn('evidence_status = "required"', block)
            block = block.replace(
                "evidence:evidence/STAND.DRIVER.evidence.json",
                "evidence:evidence/STAND.DRIVER.json",
                1,
            )
            toml_path.write_text(head + stand_block_old + block + sep + rest, encoding="utf-8")
            errs_unverified = check_arch_docs.check_repo_consistency(copy_root, mode="design")
            self.assertTrue(
                any(
                    "Design evidence check" in e
                    and "STAND.DRIVER" in e
                    and "must end with `.evidence.json`" in e
                    for e in errs_unverified
                ),
                errs_unverified,
            )

        # (4a) Negative test: < 13 contracts in ARCHITECTURE_CONTRACTS.md
        with tempfile.TemporaryDirectory() as td:
            copy_root = Path(td) / "few_contracts"
            _copy_minimal_repo_fixture(copy_root)
            contracts_path = copy_root / check_arch_docs.CONTRACTS_REL
            contracts_path.write_text(
                "## C01 Contract One\n## C02 Contract Two\n",
                encoding="utf-8",
            )
            errs_contracts = check_arch_docs.check_repo_consistency(copy_root, mode="design")
            self.assertTrue(
                any("expected >= 13 contracts" in e for e in errs_contracts),
                errs_contracts,
            )

        # (4b) Negative test: < 20 roadmap gates in FINAL_ROADMAP.md
        with tempfile.TemporaryDirectory() as td:
            copy_root = Path(td) / "few_gates"
            _copy_minimal_repo_fixture(copy_root)
            roadmap_path = copy_root / check_arch_docs.ROADMAP_REL
            roadmap_path.write_text(
                "## G-PROCESS\n## G-FENCE\n",
                encoding="utf-8",
            )
            errs_gates = check_arch_docs.check_repo_consistency(copy_root, mode="design")
            self.assertTrue(
                any("expected >= 20 gate headings, found 2." in e for e in errs_gates),
                errs_gates,
            )

        # (4c) Negative tests: missing and contradictory v1.1 ADR / feasibility docs
        v11_docs = (
            "docs/rust/execution/decisions/ADR-15a-clock-boot-id-and-execution-ports.md",
            "docs/rust/execution/decisions/ADR-15b-sim-runtime-numerics-and-world-snapshot.md",
            "docs/rust/execution/decisions/ADR-16-kernel-deadman-switch-and-os-isolation.md",
            "docs/architecture/PHASE_0B_FEASIBILITY_REPORT.md",
        )
        forbidden_phrase = check_arch_docs.FORBIDDEN_CONTRADICTION_PHRASES[0]
        for rel in v11_docs:
            with self.subTest(v11_missing=rel), tempfile.TemporaryDirectory() as td:
                copy_root = Path(td) / "missing_v11"
                _copy_minimal_repo_fixture(copy_root)
                (copy_root / rel).unlink()
                errs_missing = check_arch_docs.check_repo_consistency(copy_root, mode="design")
                self.assertTrue(
                    any("Missing required v1.1 architecture doc" in e and rel in e for e in errs_missing),
                    (rel, errs_missing),
                )
            with self.subTest(v11_contradiction=rel), tempfile.TemporaryDirectory() as td:
                copy_root = Path(td) / "contradict_v11"
                _copy_minimal_repo_fixture(copy_root)
                doc_path = copy_root / rel
                doc_path.write_text(
                    doc_path.read_text(encoding="utf-8") + f"\n{forbidden_phrase}\n",
                    encoding="utf-8",
                )
                errs_contra = check_arch_docs.check_repo_consistency(copy_root, mode="design")
                self.assertTrue(
                    any("contains forbidden contradiction phrase" in e and rel in e for e in errs_contra),
                    (rel, errs_contra),
                )

        # (5) main() safely prints stderr diagnostics containing lone surrogates
        stderr_buf = io.StringIO()
        with (
            mock.patch.object(
                check_arch_docs,
                "check_repo_consistency",
                return_value=["Leak-Guard (B5): invalid path `bad\udcffname.bin`."],
            ),
            contextlib.redirect_stderr(stderr_buf),
        ):
            rc = check_arch_docs.main(["--repo-root", str(REPO_ROOT)])
        self.assertEqual(rc, 1)
        stderr_out = stderr_buf.getvalue()
        self.assertIn("\\udcff", stderr_out)
        stderr_out.encode("utf-8")

    def test_round13_ico_single_png_metadata_no_double_count_and_old_plan_symlink(self) -> None:
        # >= 64 KiB .ico with a single 35 KiB PNG metadata chunk must pass without double-counting
        ihdr_128 = struct.pack(">IIBBBBB", 128, 128, 8, 6, 0, 0, 0)
        raw_128 = (b"\x00" + (b"\x01\x02\x03\x04" * 128)) * 128
        idat_128 = zlib.compress(raw_128, level=0)
        ico_png_35k = (
            b"\x89PNG\r\n\x1a\n"
            + _png_chunk(b"IHDR", ihdr_128)
            + _png_chunk(b"tEXt", b"k\x00" + (b"I" * (35 * 1024)))
            + _png_chunk(b"IDAT", idat_128)
            + _png_chunk(b"IEND", b"")
        )
        dir_end = 6 + 16
        ico_entry = struct.pack("<BBBBHHII", 128, 128, 0, 0, 1, 32, len(ico_png_35k), dir_end)
        ico_35k = b"\x00\x00\x01\x00" + struct.pack("<H", 1) + ico_entry + ico_png_35k
        self.assertGreaterEqual(len(ico_35k), check_arch_docs.LEAK_GUARD_MAX_BINARY_BYTES)

        ico_budget = [0]
        ico_png_offsets: set[int] = set()
        self.assertTrue(
            check_arch_docs._has_valid_image_magic(
                ".ico",
                ico_35k,
                check_acpi=False,
                metadata_budget=ico_budget,
                validated_png_offsets=ico_png_offsets,
            )
        )
        self.assertEqual(ico_png_offsets, {dir_end})
        self.assertGreaterEqual(ico_budget[0], 35 * 1024)
        self.assertLess(ico_budget[0], check_arch_docs.LEAK_GUARD_MAX_BINARY_BYTES)

        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            (repo / "assets").mkdir()
            (repo / "assets/single_meta.ico").write_bytes(ico_35k)
            errs = check_arch_docs.check_firmware_leak_guard(
                repo,
                tracked_files=["assets/single_meta.ico"],
            )
            self.assertEqual(errs, [])

        # Dangling symlink at docs/architecture/OLD_PLAN_NAME is also caught
        if os.name != "nt":
            with tempfile.TemporaryDirectory() as td:
                copy_root = Path(td) / "old_plan_symlink"
                _copy_minimal_repo_fixture(copy_root)
                old_link = copy_root / "docs/architecture" / check_arch_docs.OLD_PLAN_NAME
                old_link.symlink_to("nonexistent_target.md")
                self.assertFalse(old_link.exists())
                self.assertTrue(old_link.is_symlink())
                errs_link = check_arch_docs.check_repo_consistency(copy_root, mode="design")
                self.assertTrue(
                    any("Old versioned plan file still exists" in e for e in errs_link),
                    errs_link,
                )


    def test_round14_nested_png_in_ztxt_asl_oversized_and_depth_limit(self) -> None:
        def _png_with_ztxt(ztxt_payload: bytes) -> bytes:
            base = _make_valid_png(1, 1)
            iend = _png_chunk(b"IEND", b"")
            assert base.endswith(iend)
            ztxt = _png_chunk(b"zTXt", b"k\x00\x00" + zlib.compress(ztxt_payload, level=9))
            return base[:-len(iend)] + ztxt + iend

        # 1. Nested PNG inside zTXt carrying ASL signature is rejected
        asl_payload = b"Definition" + b'Block ("dsdt.aml", "DSDT", 2, "OEM", "LEAK", 1) {}\n'
        inner_asl_png = _png_with_ztxt(asl_payload)
        outer_asl_png = _png_with_ztxt(inner_asl_png)
        err_asl = check_arch_docs._scan_png_compressed_metadata_for_leaks(outer_asl_png)
        self.assertIsNotNone(err_asl)
        self.assertIn("ACPI/ASL", err_asl or "")
        self.assertFalse(check_arch_docs._is_valid_png_structure(outer_asl_png))

        # 2. Nested PNG inside zTXt carrying >64 KiB decompressed metadata is rejected
        inner_big_png = _png_with_ztxt(b"A" * (check_arch_docs.LEAK_GUARD_MAX_BINARY_BYTES + 1024))
        outer_big_png = _png_with_ztxt(inner_big_png)
        self.assertLess(len(inner_big_png), 1024)
        err_big = check_arch_docs._scan_png_compressed_metadata_for_leaks(outer_big_png)
        self.assertIsNotNone(err_big)
        self.assertFalse(check_arch_docs._is_valid_png_structure(outer_big_png))

        # 3. Exceeding max_depth=4 fails closed
        nested = _make_valid_png(1, 1)
        for _ in range(5):
            nested = _png_with_ztxt(nested)
        err_depth = check_arch_docs._scan_png_compressed_metadata_for_leaks(nested)
        self.assertIsNotNone(err_depth)
        self.assertIn("recursion depth", err_depth or "")
        self.assertFalse(check_arch_docs._is_valid_png_structure(nested))

        # 4. Benign depth-1 nested PNG passes
        benign_outer = _png_with_ztxt(_png_with_ztxt(b"harmless nested note"))
        self.assertIsNone(check_arch_docs._scan_png_compressed_metadata_for_leaks(benign_outer))
        self.assertTrue(check_arch_docs._is_valid_png_structure(benign_outer))

    def test_round14_dod_arithmetic_duplicate_headings(self) -> None:
        base_plan = (
            "### 5.1. Definition of Done (2 пунктов)\n"
            "1. **Group A (2):** items\n"
            "#### 5.1.1. Gate policy\n"
            "Status must remain BLOCKED until verified.\n"
        )
        self.assertEqual(check_arch_docs.check_dod_arithmetic(base_plan), [])

        dup_s51 = base_plan + "\n### 5.1. Duplicate Section (2 пунктов)\n"
        errs_s51 = check_arch_docs.check_dod_arithmetic(dup_s51)
        self.assertTrue(any("Duplicate §5.1 heading" in e for e in errs_s51), errs_s51)

        dup_s511 = base_plan + "\n#### 5.1.1. Duplicate Gate Policy\nBLOCKED\n"
        errs_s511 = check_arch_docs.check_dod_arithmetic(dup_s511)
        self.assertTrue(any("Duplicate §5.1.1 heading" in e for e in errs_s511), errs_s511)

    def test_round14_untested_failure_branches(self) -> None:
        # 1. parse_writestate_variants missing enum & missing required variants
        with self.assertRaises(ValueError):
            check_arch_docs.parse_writestate_variants("# No enum here\n")

        with tempfile.TemporaryDirectory() as td:
            copy_root = Path(td) / "missing_enum"
            _copy_minimal_repo_fixture(copy_root)
            plan_path = copy_root / check_arch_docs.PLAN_REL
            plan_orig = plan_path.read_text(encoding="utf-8")
            plan_path.write_text(plan_orig.replace("pub enum WriteState", "pub enum OtherState"), encoding="utf-8")
            errs_missing_enum = check_arch_docs.check_repo_consistency(copy_root, mode="design")
            self.assertTrue(
                any("Could not locate `pub enum WriteState`" in e for e in errs_missing_enum),
                errs_missing_enum,
            )

            copy_root2 = Path(td) / "missing_variant"
            _copy_minimal_repo_fixture(copy_root2)
            plan_path2 = copy_root2 / check_arch_docs.PLAN_REL
            plan_path2.write_text(
                plan_orig.replace("CompensationConflict,", "// removed"),
                encoding="utf-8",
            )
            errs_missing_var = check_arch_docs.check_repo_consistency(copy_root2, mode="design")
            self.assertTrue(
                any("WriteState missing required variants" in e and "CompensationConflict" in e for e in errs_missing_var),
                errs_missing_var,
            )

        # 2. check_traceability_graph: duplicate id, non-table entry, missing string id
        valid_contracts, valid_gates = self._valid_contracts_and_gates()
        live_toml = self._load_live_toml()
        first_req = copy.deepcopy(live_toml["requirement"][0])
        bad_reqs = [
            "not-a-table",
            {"id": ""},
            {"id": 123},
            first_req,
            copy.deepcopy(first_req),
        ]
        errs_trace = check_arch_docs.check_traceability_graph(
            {"requirement": bad_reqs}, valid_contracts, valid_gates
        )
        self.assertTrue(any("is not a table" in e for e in errs_trace), errs_trace)
        self.assertTrue(any("missing string `id`" in e for e in errs_trace), errs_trace)
        self.assertTrue(any(f"duplicate requirement id `{first_req['id']}`" in e for e in errs_trace), errs_trace)

        # 3. check_repo_consistency: malformed TOML, invalid trust_anchors.json in design mode,
        #    missing crates/xtask/src/main.rs, parse_versioned_manifests_count missing constant,
        #    MIGRATION_REL manifest-count mismatch
        with self.assertRaises(ValueError):
            check_arch_docs.parse_versioned_manifests_count("fn main() {}")

        with tempfile.TemporaryDirectory() as td:
            # 3a. Malformed TOML
            r_toml = Path(td) / "bad_toml"
            _copy_minimal_repo_fixture(r_toml)
            (r_toml / check_arch_docs.TRACEABILITY_REL).write_text("[[requirement]\n broken =", encoding="utf-8")
            errs_toml = check_arch_docs.check_repo_consistency(r_toml, mode="design")
            self.assertTrue(any("Failed to parse" in e for e in errs_toml), errs_toml)

            # 3b. Invalid trust_anchors.json in mode="design"
            r_ta = Path(td) / "bad_ta"
            _copy_minimal_repo_fixture(r_ta)
            (r_ta / check_arch_docs.TRUST_ANCHORS_REL).write_text("{not valid json", encoding="utf-8")
            errs_ta = check_arch_docs.check_repo_consistency(r_ta, mode="design")
            self.assertTrue(any("Design evidence check:" in e and "invalid trust anchors JSON" in e for e in errs_ta), errs_ta)

            # 3c. Missing crates/xtask/src/main.rs
            r_xtask = Path(td) / "missing_xtask"
            _copy_minimal_repo_fixture(r_xtask)
            (r_xtask / check_arch_docs.XTASK_MAIN_REL).unlink()
            errs_xtask = check_arch_docs.check_repo_consistency(r_xtask, mode="design")
            self.assertTrue(
                any(f"Missing {check_arch_docs.XTASK_MAIN_REL}" in e for e in errs_xtask),
                errs_xtask,
            )

            # 3d. Missing VERSIONED_MANIFESTS constant in crates/xtask/src/main.rs
            r_const = Path(td) / "missing_const"
            _copy_minimal_repo_fixture(r_const)
            (r_const / check_arch_docs.XTASK_MAIN_REL).write_text("fn main() {}\n", encoding="utf-8")
            errs_const = check_arch_docs.check_repo_consistency(r_const, mode="design")
            self.assertTrue(
                any("Could not locate `const VERSIONED_MANIFESTS`" in e for e in errs_const),
                errs_const,
            )

            # 3e. MIGRATION_REL manifest-count mismatch
            r_mig = Path(td) / "mig_mismatch"
            _copy_minimal_repo_fixture(r_mig)
            mig_path = r_mig / check_arch_docs.MIGRATION_REL
            mig_text = mig_path.read_text(encoding="utf-8")
            live_count = check_arch_docs.parse_versioned_manifests_count(
                (r_mig / check_arch_docs.XTASK_MAIN_REL).read_text(encoding="utf-8")
            )
            mig_path.write_text(
                mig_text.replace(f"{live_count} версионируемых манифестов", "999 версионируемых манифестов")
                .replace(f"{live_count} манифестов", "999 манифестов")
                .replace(f"`{live_count}` манифестов", "`999` манифестов"),
                encoding="utf-8",
            )
            errs_mig = check_arch_docs.check_repo_consistency(r_mig, mode="design")
            self.assertTrue(
                any(check_arch_docs.MIGRATION_REL in e and f"missing `{live_count} манифестов` reference" in e for e in errs_mig),
                errs_mig,
            )

        # 4. check_release_evidence_gate: unsupported target_release, repo_root=None with valid .evidence.json,
        #    explicit trust_anchors_path
        minimal_verified_toml = {
            "requirement": [
                {
                    "id": "A01-01",
                    "release": "1.2.0",
                    "status": "verified",
                    "evidence_status": "verified",
                    "evidence": ["evidence/a01.evidence.json"],
                }
            ]
        }
        errs_unsup = check_arch_docs.check_release_evidence_gate(minimal_verified_toml, "9.9.9")
        self.assertTrue(any("Unsupported target release `9.9.9`" in e for e in errs_unsup), errs_unsup)

        errs_no_root = check_arch_docs.check_release_evidence_gate(
            minimal_verified_toml, "1.2.0", repo_root=None
        )
        self.assertTrue(
            any("`repo_root` is required to verify signed evidence artifacts" in e for e in errs_no_root),
            errs_no_root,
        )

        with tempfile.TemporaryDirectory() as td:
            tmp_root = Path(td) / "repo"
            (tmp_root / "evidence").mkdir(parents=True)
            custom_ta = Path(td) / "custom_trust_anchors.json"
            custom_ta.write_text(json.dumps({"schema_version": 2, "signers": []}), encoding="utf-8")
            errs_explicit_ta = check_arch_docs.check_release_evidence_gate(
                minimal_verified_toml,
                "1.2.0",
                repo_root=tmp_root,
                trust_anchors_path=custom_ta,
            )
            self.assertTrue(
                any("unsupported trust anchors schema_version" in e and str(custom_ta) in e for e in errs_explicit_ta),
                errs_explicit_ta,
            )

        # 5. _verify_signed_evidence_record: malformed JSON, non-object JSON, missing workflow,
        #    invalid release_revision, unresolvable artifact_path
        with tempfile.TemporaryDirectory() as td:
            tmp_root = Path(td) / "ev_repo"
            ev_dir = tmp_root / "evidence"
            ev_dir.mkdir(parents=True)

            bad_json = ev_dir / "bad.evidence.json"
            bad_json.write_text("{broken", encoding="utf-8")
            errs_bad_json = check_arch_docs._verify_signed_evidence_record(
                req_id="A01-01",
                req_rank=1,
                target_release="1.2.0",
                target_rank=1,
                evidence_rel="evidence/bad.evidence.json",
                repo_root=tmp_root,
                anchors={},
                expected_revision="a" * 40,
                has_git=False,
                git_cache={},
            )
            self.assertTrue(any("invalid evidence JSON" in e for e in errs_bad_json), errs_bad_json)

            non_obj = ev_dir / "list.evidence.json"
            non_obj.write_text("[1, 2, 3]", encoding="utf-8")
            errs_non_obj = check_arch_docs._verify_signed_evidence_record(
                req_id="A01-01",
                req_rank=1,
                target_release="1.2.0",
                target_rank=1,
                evidence_rel="evidence/list.evidence.json",
                repo_root=tmp_root,
                anchors={},
                expected_revision="a" * 40,
                has_git=False,
                git_cache={},
            )
            self.assertTrue(any("evidence record must be a JSON object" in e for e in errs_non_obj), errs_non_obj)

            bad_fields = ev_dir / "fields.evidence.json"
            bad_fields.write_text(
                json.dumps(
                    {
                        "schema_version": check_arch_docs.EVIDENCE_SCHEMA_VERSION,
                        "requirement_id": "A01-01",
                        "target_release": "1.2.0",
                        "workflow": "   ",
                        "status": "passed",
                        "release_revision": "not-a-40-hex-sha",
                        "artifact_path": "../outside.log",
                        "artifact_sha256": "0" * 64,
                    }
                ),
                encoding="utf-8",
            )
            errs_fields = check_arch_docs._verify_signed_evidence_record(
                req_id="A01-01",
                req_rank=1,
                target_release="1.2.0",
                target_rank=1,
                evidence_rel="evidence/fields.evidence.json",
                repo_root=tmp_root,
                anchors={},
                expected_revision="a" * 40,
                has_git=False,
                git_cache={},
            )
            self.assertTrue(any("missing producing `workflow`" in e for e in errs_fields), errs_fields)
            self.assertTrue(any("invalid 40-hex `release_revision`" in e for e in errs_fields), errs_fields)
            self.assertTrue(any("does not resolve inside repo root" in e for e in errs_fields), errs_fields)

    def test_round14_verify_hybrid_pqc_signature_positive_and_negative(self) -> None:
        # Unit test wrapper behavior directly (always runs)
        with mock.patch.object(
            check_arch_docs, "_verify_hybrid_pqc_signature_detailed", return_value=(True, None)
        ) as m_ok:
            self.assertTrue(
                check_arch_docs.verify_hybrid_pqc_signature(
                    "11" * 32, "22" * 2592, b"payload", "33" * 64, "44" * 4627
                )
            )
            m_ok.assert_called_once()

        with mock.patch.object(
            check_arch_docs, "_verify_hybrid_pqc_signature_detailed", return_value=(False, "bad sig")
        ) as m_fail:
            self.assertFalse(
                check_arch_docs.verify_hybrid_pqc_signature(
                    "11" * 32, "22" * 2592, b"payload", "33" * 64, "44" * 4627
                )
            )
            m_fail.assert_called_once()

        # Real cryptographic positive/negative check (fails closed in CI if ucc-e6-verify is missing)
        verifier_bin = self._require_ucc_e6_verify_bin()
        payload = b"ucc-round14-hybrid-pqc-test-payload"
        signed = self._sign_hybrid_via_cli(verifier_bin, "42" * 32, "a4" * 32, payload)
        self.assertTrue(
            check_arch_docs.verify_hybrid_pqc_signature(
                signed["ed25519_public_key_hex"],
                signed["ml_dsa_87_public_key_hex"],
                payload,
                signed["ed25519_signature_hex"],
                signed["ml_dsa_87_signature_hex"],
                pqc_verifier_bin=verifier_bin,
            )
        )
        self.assertFalse(
            check_arch_docs.verify_hybrid_pqc_signature(
                signed["ed25519_public_key_hex"],
                signed["ml_dsa_87_public_key_hex"],
                payload + b"-tampered",
                signed["ed25519_signature_hex"],
                signed["ml_dsa_87_signature_hex"],
                pqc_verifier_bin=verifier_bin,
            )
        )

    def test_round15_transition_closure_markdown_formatted_label(self) -> None:
        declared = {"Prepared", "Committed"}
        bold_plan = "- **Transition**: Running → GhostState\n"
        errs_bold = check_arch_docs.check_transition_closure(bold_plan, declared)
        self.assertTrue(any("`GhostState`" in e for e in errs_bold), errs_bold)

        code_plan = "- `Transition`: Running → PhantomState\n"
        errs_code = check_arch_docs.check_transition_closure(code_plan, declared)
        self.assertTrue(any("`PhantomState`" in e for e in errs_code), errs_code)

    def test_round15_fail_closed_branches(self) -> None:
        # 1. _verify_hybrid_pqc_signature_detailed (:750 invalid hex length, :753 missing binary)
        with self.subTest("hybrid_pqc_invalid_hex_length"):
            ok, err = check_arch_docs._verify_hybrid_pqc_signature_detailed(
                "abcd", "22" * 2592, b"payload", "33" * 64, "44" * 4627
            )
            self.assertFalse(ok)
            self.assertIn("invalid hex length", err or "")

        with self.subTest("hybrid_pqc_missing_verifier_bin"):
            with mock.patch.object(check_arch_docs, "_resolve_pqc_verifier_cmd", return_value=None):
                ok, err = check_arch_docs._verify_hybrid_pqc_signature_detailed(
                    "11" * 32, "22" * 2592, b"payload", "33" * 64, "44" * 4627
                )
            self.assertFalse(ok)
            self.assertIn("`ucc-e6-verify` not found", err or "")

        # 2. _load_trust_anchors (:805, :815, :820, :829, :843)
        with tempfile.TemporaryDirectory() as td:
            td_path = Path(td)

            with self.subTest("trust_anchors_not_found"):
                anchors, errs = check_arch_docs._load_trust_anchors(td_path / "missing.json")
                self.assertEqual(anchors, {})
                self.assertTrue(any("trust anchors file not found" in e for e in errs), errs)

            with self.subTest("trust_anchors_empty_signers"):
                ta_empty = td_path / "empty_signers.json"
                ta_empty.write_text(
                    json.dumps({"schema_version": check_arch_docs.EVIDENCE_SCHEMA_VERSION, "registry_epoch": 1, "trust_floor_epoch": 1, "signers": []}),
                    encoding="utf-8",
                )
                anchors, errs = check_arch_docs._load_trust_anchors(ta_empty)
                self.assertEqual(anchors, {})
                self.assertTrue(any("must contain a non-empty `signers` list" in e for e in errs), errs)

            with self.subTest("trust_anchors_bad_entries"):
                ta_entries = td_path / "bad_entries.json"
                ta_entries.write_text(
                    json.dumps(
                        {
                            "schema_version": check_arch_docs.EVIDENCE_SCHEMA_VERSION,
                            "registry_epoch": 1,
                            "trust_floor_epoch": 1,
                            "signers": [
                                "not-an-object",
                                {"key_id": "   "},
                                {
                                    "key_id": "bad-composite-key",
                                    "algorithm": check_arch_docs.EVIDENCE_SIGNATURE_ALGORITHM,
                                    "ed25519_public_key_hex": "deadbeef",
                                    "ml_dsa_87_public_key_hex": "22" * 2592,
                                    "key_fingerprint_sha256": "33" * 32,
                                    "status": "active",
                                },
                            ],
                        }
                    ),
                    encoding="utf-8",
                )
                anchors, errs = check_arch_docs._load_trust_anchors(ta_entries)
                self.assertEqual(anchors, {})
                self.assertTrue(any("entry #0 must be an object" in e for e in errs), errs)
                self.assertTrue(any("entry #1 missing valid `key_id`" in e for e in errs), errs)
                self.assertTrue(
                    any("signer `bad-composite-key` has invalid" in e and "composite public key or fingerprint" in e for e in errs),
                    errs,
                )

        # 3. check_release_evidence_gate (:1137, :1143, :1179)
        with self.subTest("release_gate_missing_evidence_list"):
            toml_empty_ev = {
                "requirement": [
                    {
                        "id": "A01-01",
                        "release": "1.2.0",
                        "status": "verified",
                        "evidence_status": "verified",
                        "evidence": [],
                    }
                ]
            }
            errs = check_arch_docs.check_release_evidence_gate(toml_empty_ev, "1.2.0")
            self.assertTrue(any("missing evidence entries" in e for e in errs), errs)

        with self.subTest("release_gate_empty_evidence_entry"):
            toml_blank_item = {
                "requirement": [
                    {
                        "id": "A01-01",
                        "release": "1.2.0",
                        "status": "verified",
                        "evidence_status": "verified",
                        "evidence": ["   "],
                    }
                ]
            }
            errs = check_arch_docs.check_release_evidence_gate(toml_blank_item, "1.2.0")
            self.assertTrue(any("empty evidence entry" in e for e in errs), errs)

        with self.subTest("release_gate_unresolvable_default_trust_anchors"):
            with tempfile.TemporaryDirectory() as td:
                tmp_root = Path(td) / "repo"
                (tmp_root / "evidence").mkdir(parents=True)
                toml_signed = {
                    "requirement": [
                        {
                            "id": "A01-01",
                            "release": "1.2.0",
                            "status": "verified",
                            "evidence_status": "verified",
                            "evidence": ["evidence/a01.evidence.json"],
                        }
                    ]
                }
                errs = check_arch_docs.check_release_evidence_gate(
                    toml_signed, "1.2.0", repo_root=tmp_root, trust_anchors_path=None
                )
                self.assertTrue(
                    any(
                        f"trust anchors file `{check_arch_docs.TRUST_ANCHORS_REL}` does not resolve inside repo root"
                        in e
                        for e in errs
                    ),
                    errs,
                )

    def test_round15_additional_branch_coverage(self) -> None:
        with self.subTest("dod_arithmetic_ungrouped_s51_body"):
            ungrouped_plan = (
                "### 5.1. Definition of Done (2 пунктов)\n"
                "Plain prose body without numbered bold DoD groups.\n"
                "#### 5.1.1. Gate policy\n"
                "Status must remain BLOCKED until verified.\n"
            )
            errs = check_arch_docs.check_dod_arithmetic(ungrouped_plan)
            self.assertTrue(any("No numbered DoD groups found in §5.1." in e for e in errs), errs)

        with self.subTest("ico_dib_paletted_8bpp_and_invalid_bi_clr_used"):
            # 4x4 8-bpp paletted DIB: biHeight=8 (2*4), xor_stride=4, and_stride=4
            hdr_default_palette = struct.pack("<IiiHHIIiiII", 40, 4, 8, 1, 8, 0, 0, 0, 0, 0, 0)
            dib_default = hdr_default_palette + b"\x00" * (256 * 4 + 4 * 4 + 4 * 4)
            self.assertTrue(check_arch_docs._is_valid_ico_dib(dib_default, 0, len(dib_default)))

            hdr_16_colors = struct.pack("<IiiHHIIiiII", 40, 4, 8, 1, 8, 0, 0, 0, 0, 16, 0)
            dib_16 = hdr_16_colors + b"\x00" * (16 * 4 + 4 * 4 + 4 * 4)
            self.assertTrue(check_arch_docs._is_valid_ico_dib(dib_16, 0, len(dib_16)))

            hdr_invalid_clr_used = struct.pack("<IiiHHIIiiII", 40, 4, 8, 1, 8, 0, 0, 0, 0, 257, 0)
            dib_invalid = hdr_invalid_clr_used + b"\x00" * (257 * 4 + 4 * 4 + 4 * 4)
            self.assertFalse(check_arch_docs._is_valid_ico_dib(dib_invalid, 0, len(dib_invalid)))

        with self.subTest("check_repo_consistency_release_gate_missing_target_release"):
            with self._cached_live_leak_guard():
                errs = check_arch_docs.check_repo_consistency(REPO_ROOT, mode="release-gate")
            self.assertTrue(
                any("`--target-release` is required when `--mode release-gate` is selected." in e for e in errs),
                errs,
            )


    def test_candidate_manifest_schema_file_is_valid_draft_2020_12(self) -> None:
        schema_path = REPO_ROOT / check_arch_docs.CANDIDATE_MANIFEST_SCHEMA_REL
        self.assertTrue(schema_path.is_file(), f"Missing schema file: {schema_path}")
        schema = json.loads(schema_path.read_text(encoding="utf-8"))
        self.assertEqual(schema.get("$schema"), "https://json-schema.org/draft/2020-12/schema")
        self.assertEqual(schema.get("type"), "object")
        self.assertIs(schema.get("additionalProperties"), False)
        for field in (
            "schema_version",
            "release_version",
            "source_tree_sha",
            "target_triple",
            "features",
            "toolchain",
            "artifacts",
            "required_suites",
            "suite_report_path",
            "evidence_refs",
        ):
            self.assertIn(field, schema.get("required", []), f"Schema missing required field {field}")
            self.assertIn(field, schema.get("properties", {}), f"Schema missing property {field}")
        self.assertIn("reused_components", schema.get("properties", {}))
        self.assertEqual(
            schema["properties"]["required_suites"]["items"]["properties"]["passed"]["minimum"],
            1,
        )

    def test_candidate_manifest_positive_mock_release_and_negative_controls(self) -> None:
        verifier_bin = self._require_ucc_e6_verify_bin()

        ed_seed = "55" * 32
        ml_seed = "c7" * 32
        probe = self._sign_hybrid_via_cli(verifier_bin, ed_seed, ml_seed, b"candidate-probe")
        ed_pub_hex = probe["ed25519_public_key_hex"]
        ml_pub_hex = probe["ml_dsa_87_public_key_hex"]
        fp_hex = probe["key_fingerprint_sha256"]

        source_tree_sha = "a" * 40
        post_commit_sha = "b" * 40
        reused_source_sha = "c" * 40
        target_triple = "x86_64-unknown-linux-gnu"

        def build_signed_evidence(
            *,
            req_id: str,
            release_revision: str,
            art_path: str,
            art_bytes: bytes,
            tested_source_tree_sha: str | None = None,
            target_triple: str | None = None,
            component_digest: str | None = None,
            target_release: str = "1.2.0",
            workflow: str = ".github/workflows/release.yml",
        ) -> dict:
            rec: dict = {
                "schema_version": 3,
                "requirement_id": req_id,
                "target_release": target_release,
                "workflow": workflow,
                "status": "passed",
                "release_revision": release_revision,
                "artifact_path": art_path,
                "artifact_sha256": hashlib.sha256(art_bytes).hexdigest(),
                "signer_key_id": "ci-candidate-signer-v3",
                "signature_algorithm": "hybrid-ed25519-ml-dsa-87",
            }
            if tested_source_tree_sha is not None:
                rec["tested_source_tree_sha"] = tested_source_tree_sha
            if target_triple is not None:
                rec["target_triple"] = target_triple
            if component_digest is not None:
                rec["component_digest"] = component_digest
            payload = check_arch_docs.canonical_evidence_payload(rec)
            signed = self._sign_hybrid_via_cli(verifier_bin, ed_seed, ml_seed, payload)
            rec["ed25519_signature_hex"] = signed["ed25519_signature_hex"]
            rec["ml_dsa_87_signature_hex"] = signed["ml_dsa_87_signature_hex"]
            return rec

        with tempfile.TemporaryDirectory() as td:
            root = Path(td) / "repo"
            art_dir = Path(td) / "dist"
            (root / "evidence" / "artifacts").mkdir(parents=True)
            art_dir.mkdir(parents=True)

            # Write trust anchors
            anchors_doc = {
                "schema_version": 3,
                "registry_epoch": 1,
                "trust_floor_epoch": 1,
                "signers": [
                    {
                        "key_id": "ci-candidate-signer-v3",
                        "algorithm": "hybrid-ed25519-ml-dsa-87",
                        "status": "active",
                        "created_at_epoch": 1,
                        "expires_at_epoch": 1000,
                        "ed25519_public_key_hex": ed_pub_hex,
                        "ml_dsa_87_public_key_hex": ml_pub_hex,
                        "key_fingerprint_sha256": fp_hex,
                        "allowed_workflows": [
                            ".github/workflows/release.yml",
                            "local-driver-in-vm-attestation",
                        ],
                    }
                ],
            }
            anchors_path = root / "evidence" / "trust_anchors.json"
            anchors_path.write_text(json.dumps(anchors_doc, indent=2), encoding="utf-8")

            # Write real artifact files
            tarball_bytes = b"UCC-RELEASE-TARBALL-1.2.0-BYTES\n"
            pkg_bytes = b"PKGBUILD-1.2.0-BYTES\n"
            reused_driver_bytes = b"UWCC-DKMS-DRIVER-BLOB-v1.2.0\n"
            (art_dir / "ucc-1.2.0.tar.gz").write_bytes(tarball_bytes)
            (art_dir / "PKGBUILD").write_bytes(pkg_bytes)
            (root / "evidence" / "artifacts" / "uwcc_driver_report.json").write_bytes(
                reused_driver_bytes
            )

            suite_report_doc = {
                "schema_version": 1,
                "suites": [
                    {"name": "workspace-release-tests", "passed": 120, "failed": 0, "skipped": 0},
                    {"name": "qt6-ctest", "passed": 27, "failed": 0, "skipped": 1},
                ],
            }
            suite_report_bytes = (json.dumps(suite_report_doc, indent=2) + "\n").encode("utf-8")
            (art_dir / "verify-suite-counts.json").write_bytes(suite_report_bytes)

            tarball_sha = hashlib.sha256(tarball_bytes).hexdigest()
            pkg_sha = hashlib.sha256(pkg_bytes).hexdigest()
            suite_report_sha = hashlib.sha256(suite_report_bytes).hexdigest()
            reused_digest = hashlib.sha256(reused_driver_bytes).hexdigest()

            # 1) Direct exact-SHA signed evidence referencing tarball artifact
            ev_direct = build_signed_evidence(
                req_id="M16.CORE",
                release_revision=source_tree_sha,
                art_path="ucc-1.2.0.tar.gz",
                art_bytes=tarball_bytes,
                target_triple=target_triple,
            )
            (root / "evidence" / "M16.CORE.evidence.json").write_text(
                json.dumps(ev_direct, indent=2), encoding="utf-8"
            )

            # 2) Post-source-tree signed evidence (committed at descendant SHA, bound via tested_source_tree_sha)
            ev_post = build_signed_evidence(
                req_id="STAND.TIER2",
                release_revision=post_commit_sha,
                tested_source_tree_sha=source_tree_sha,
                art_path="PKGBUILD",
                art_bytes=pkg_bytes,
                target_triple=target_triple,
            )
            (root / "evidence" / "STAND.TIER2.evidence.json").write_text(
                json.dumps(ev_post, indent=2), encoding="utf-8"
            )

            # 3) Reused component signed evidence
            ev_reused = build_signed_evidence(
                req_id="STAND.DRIVER",
                release_revision=reused_source_sha,
                art_path="evidence/artifacts/uwcc_driver_report.json",
                art_bytes=reused_driver_bytes,
                target_triple=target_triple,
                component_digest=reused_digest,
                workflow="local-driver-in-vm-attestation",
            )
            (root / "evidence" / "STAND.DRIVER.evidence.json").write_text(
                json.dumps(ev_reused, indent=2), encoding="utf-8"
            )

            base_manifest = {
                "schema_version": 1,
                "release_version": "1.2.0",
                "source_tree_sha": source_tree_sha,
                "target_triple": target_triple,
                "features": ["default", "dbus"],
                "toolchain": {
                    "rust": "rustc 1.99.1",
                    "cmake_build_type": "RelWithDebInfo",
                },
                "artifacts": [
                    {
                        "name": "ucc-1.2.0.tar.gz",
                        "kind": "tarball",
                        "target": target_triple,
                        "sha256": tarball_sha,
                        "path": "ucc-1.2.0.tar.gz",
                    },
                    {
                        "name": "PKGBUILD",
                        "kind": "package",
                        "target": target_triple,
                        "sha256": pkg_sha,
                        "path": "PKGBUILD",
                    },
                    {
                        "name": "verify-suite-counts.json",
                        "kind": "report",
                        "target": target_triple,
                        "sha256": suite_report_sha,
                        "path": "verify-suite-counts.json",
                    },
                ],
                "suite_report_path": "verify-suite-counts.json",
                "required_suites": [
                    {
                        "suite": "workspace-release-tests",
                        "executable": "cargo test --workspace --release --locked",
                        "runner": "ubuntu-24.04",
                        "passed": 120,
                        "failed": 0,
                        "skipped": 0,
                        "skip_reasons": [],
                    },
                    {
                        "suite": "qt6-ctest",
                        "executable": "ctest --output-on-failure",
                        "runner": "ubuntu-24.04",
                        "passed": 27,
                        "failed": 0,
                        "skipped": 1,
                        "skip_reasons": ["hardware_ec_probe requires physical EC device"],
                    },
                ],
                "reused_components": [
                    {
                        "component_id": "uwcc-dkms-driver",
                        "source_tree_sha": reused_source_sha,
                        "component_digest": reused_digest,
                        "equivalence_basis": "zero diff in kernel/uwcc-rs/ since verified driver VM run",
                        "evidence_ref": "evidence/STAND.DRIVER.evidence.json",
                    }
                ],
                "evidence_refs": [
                    "evidence/M16.CORE.evidence.json",
                    "evidence/STAND.TIER2.evidence.json",
                ],
            }

            manifest_path = art_dir / "candidate-manifest.json"
            manifest_path.write_text(json.dumps(base_manifest, indent=2), encoding="utf-8")

            # Positive mock release: MUST PASS with 0 errors (non-git root requires explicit expected_revision)
            errs = check_arch_docs.check_candidate_manifest(
                root,
                manifest_path,
                artifacts_dir=art_dir,
                release_version="1.2.0",
                expected_revision=source_tree_sha,
                verify_bin=verifier_bin,
                trust_anchors_path=anchors_path,
            )
            self.assertEqual(errs, [], f"Positive mock release candidate manifest must pass, got: {errs}")

            # Positive CLI invocation: --mode release-gate --candidate-manifest --artifacts-dir --expected-revision
            stdout = io.StringIO()
            stderr = io.StringIO()
            with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
                rc = check_arch_docs.main(
                    [
                        "--repo-root",
                        str(root),
                        "--mode",
                        "release-gate",
                        "--candidate-manifest",
                        str(manifest_path),
                        "--artifacts-dir",
                        str(art_dir),
                        "--expected-revision",
                        source_tree_sha,
                        "--trust-anchors",
                        str(anchors_path),
                        "--pqc-verifier",
                        str(verifier_bin),
                    ]
                )
            self.assertEqual(rc, 0, f"CLI candidate-manifest gate failed: {stderr.getvalue()}")
            self.assertIn("Candidate manifest gate", stdout.getvalue())

            # Negative control 1: tamper 1 byte of an artifact file (digest mismatch)
            with self.subTest("tamper_1_byte_artifact_digest_mismatch"):
                (art_dir / "ucc-1.2.0.tar.gz").write_bytes(tarball_bytes[:-1] + b"X")
                try:
                    tamper_errs = check_arch_docs.check_candidate_manifest(
                        root,
                        manifest_path,
                        artifacts_dir=art_dir,
                        release_version="1.2.0",
                        verify_bin=verifier_bin,
                        trust_anchors_path=anchors_path,
                    )
                    self.assertTrue(
                        any("SHA-256 mismatch" in e and "ucc-1.2.0.tar.gz" in e for e in tamper_errs),
                        tamper_errs,
                    )
                finally:
                    (art_dir / "ucc-1.2.0.tar.gz").write_bytes(tarball_bytes)

            # Negative control 2a: mutate target_triple
            with self.subTest("mutate_target_triple"):
                mut = copy.deepcopy(base_manifest)
                mut["target_triple"] = "aarch64-unknown-linux-gnu"
                mut_path = art_dir / "mut_target.json"
                mut_path.write_text(json.dumps(mut, indent=2), encoding="utf-8")
                target_errs = check_arch_docs.check_candidate_manifest(
                    root,
                    mut_path,
                    artifacts_dir=art_dir,
                    release_version="1.2.0",
                    verify_bin=verifier_bin,
                    trust_anchors_path=anchors_path,
                )
                self.assertTrue(
                    any("target_triple" in e for e in target_errs),
                    target_errs,
                )

            # Negative control 2b: mutate release_version
            with self.subTest("mutate_release_version"):
                mut = copy.deepcopy(base_manifest)
                mut["release_version"] = "1.2.1"
                mut_path = art_dir / "mut_version.json"
                mut_path.write_text(json.dumps(mut, indent=2), encoding="utf-8")
                ver_errs = check_arch_docs.check_candidate_manifest(
                    root,
                    mut_path,
                    artifacts_dir=art_dir,
                    release_version="1.2.0",
                    verify_bin=verifier_bin,
                    trust_anchors_path=anchors_path,
                )
                self.assertTrue(
                    any("release_version" in e and "1.2.1" in e for e in ver_errs),
                    ver_errs,
                )

            # Negative control 3: mutate source_tree_sha (breaks identity binding with signed evidence)
            with self.subTest("mutate_source_tree_sha"):
                mut = copy.deepcopy(base_manifest)
                mut["source_tree_sha"] = "f" * 40
                mut_path = art_dir / "mut_sha.json"
                mut_path.write_text(json.dumps(mut, indent=2), encoding="utf-8")
                sha_errs = check_arch_docs.check_candidate_manifest(
                    root,
                    mut_path,
                    artifacts_dir=art_dir,
                    release_version="1.2.0",
                    verify_bin=verifier_bin,
                    trust_anchors_path=anchors_path,
                )
                self.assertTrue(
                    any("release_revision" in e and "source_tree_sha" in e for e in sha_errs),
                    sha_errs,
                )
                self.assertTrue(
                    any("tested_source_tree_sha" in e for e in sha_errs),
                    sha_errs,
                )

            # Negative control 4a: reused_components missing equivalence_basis
            with self.subTest("reused_component_missing_equivalence_basis"):
                mut = copy.deepcopy(base_manifest)
                mut["reused_components"][0]["equivalence_basis"] = "   "
                mut_path = art_dir / "mut_reused_eq.json"
                mut_path.write_text(json.dumps(mut, indent=2), encoding="utf-8")
                eq_errs = check_arch_docs.check_candidate_manifest(
                    root,
                    mut_path,
                    artifacts_dir=art_dir,
                    release_version="1.2.0",
                    verify_bin=verifier_bin,
                    trust_anchors_path=anchors_path,
                )
                self.assertTrue(
                    any("equivalence_basis" in e for e in eq_errs),
                    eq_errs,
                )

            # Negative control 4b: reused_components mismatched component_digest
            with self.subTest("reused_component_mismatched_digest"):
                mut = copy.deepcopy(base_manifest)
                mut["reused_components"][0]["component_digest"] = "0" * 64
                mut_path = art_dir / "mut_reused_digest.json"
                mut_path.write_text(json.dumps(mut, indent=2), encoding="utf-8")
                dig_errs = check_arch_docs.check_candidate_manifest(
                    root,
                    mut_path,
                    artifacts_dir=art_dir,
                    release_version="1.2.0",
                    verify_bin=verifier_bin,
                    trust_anchors_path=anchors_path,
                )
                self.assertTrue(
                    any("component_digest" in e for e in dig_errs),
                    dig_errs,
                )

            # Negative control 5a: required_suites with skipped > 0 and empty skip_reasons
            with self.subTest("required_suites_skipped_without_reasons"):
                mut = copy.deepcopy(base_manifest)
                mut["required_suites"][1]["skip_reasons"] = []
                mut_path = art_dir / "mut_skip.json"
                mut_path.write_text(json.dumps(mut, indent=2), encoding="utf-8")
                skip_errs = check_arch_docs.check_candidate_manifest(
                    root,
                    mut_path,
                    artifacts_dir=art_dir,
                    release_version="1.2.0",
                    verify_bin=verifier_bin,
                    trust_anchors_path=anchors_path,
                )
                self.assertTrue(
                    any("skip_reasons" in e and "skipped=1" in e for e in skip_errs),
                    skip_errs,
                )

            # Negative control 5b: required_suites with failed > 0
            with self.subTest("required_suites_failed_nonzero"):
                mut = copy.deepcopy(base_manifest)
                mut["required_suites"][0]["failed"] = 1
                mut_path = art_dir / "mut_failed.json"
                mut_path.write_text(json.dumps(mut, indent=2), encoding="utf-8")
                fail_errs = check_arch_docs.check_candidate_manifest(
                    root,
                    mut_path,
                    artifacts_dir=art_dir,
                    release_version="1.2.0",
                    verify_bin=verifier_bin,
                    trust_anchors_path=anchors_path,
                )
                self.assertTrue(
                    any("`failed` must be 0" in e for e in fail_errs),
                    fail_errs,
                )

            # Negative control 5c (R6): required_suites with passed == 0
            with self.subTest("required_suites_passed_zero"):
                mut = copy.deepcopy(base_manifest)
                mut["required_suites"][0]["passed"] = 0
                mut_path = art_dir / "mut_passed_zero.json"
                mut_path.write_text(json.dumps(mut, indent=2), encoding="utf-8")
                pass_errs = check_arch_docs.check_candidate_manifest(
                    root,
                    mut_path,
                    artifacts_dir=art_dir,
                    release_version="1.2.0",
                    verify_bin=verifier_bin,
                    trust_anchors_path=anchors_path,
                )
                self.assertTrue(
                    any("`passed` must be an integer > 0" in e for e in pass_errs),
                    pass_errs,
                )

            # Negative control 6: CLI flag guards
            with self.subTest("cli_rejects_candidate_manifest_in_design_mode"):
                err_buf = io.StringIO()
                with contextlib.redirect_stderr(err_buf):
                    with self.assertRaises(SystemExit) as ctx:
                        check_arch_docs.main(["--mode", "design", "--candidate-manifest", str(manifest_path)])
                self.assertNotEqual(ctx.exception.code, 0)
                self.assertIn("--candidate-manifest is only valid", err_buf.getvalue())

            with self.subTest("cli_rejects_artifacts_dir_without_candidate_manifest"):
                err_buf = io.StringIO()
                with contextlib.redirect_stderr(err_buf):
                    with self.assertRaises(SystemExit) as ctx:
                        check_arch_docs.main(["--mode", "release-gate", "--target-release", "1.2.0", "--artifacts-dir", str(art_dir)])
                self.assertNotEqual(ctx.exception.code, 0)
                self.assertIn("--artifacts-dir requires --candidate-manifest", err_buf.getvalue())

            # Negative control 7 (F1): consistent target_triple mutation across manifest, artifacts, and evidence
            # MUST fail hybrid signature verification because target_triple is cryptographically bound.
            with self.subTest("consistent_target_triple_mutation_fails_signature"):
                new_triple = "aarch64-unknown-linux-gnu"
                mut = copy.deepcopy(base_manifest)
                mut["target_triple"] = new_triple
                for art_entry in mut["artifacts"]:
                    art_entry["target"] = new_triple
                mut_path = art_dir / "mut_consistent_triple.json"
                mut_path.write_text(json.dumps(mut, indent=2), encoding="utf-8")

                ev_files = (
                    (root / "evidence" / "M16.CORE.evidence.json", ev_direct),
                    (root / "evidence" / "STAND.TIER2.evidence.json", ev_post),
                    (root / "evidence" / "STAND.DRIVER.evidence.json", ev_reused),
                )
                try:
                    for ev_file, orig_rec in ev_files:
                        tampered_rec = copy.deepcopy(orig_rec)
                        tampered_rec["target_triple"] = new_triple
                        ev_file.write_text(json.dumps(tampered_rec, indent=2), encoding="utf-8")
                    sig_errs = check_arch_docs.check_candidate_manifest(
                        root,
                        mut_path,
                        artifacts_dir=art_dir,
                        release_version="1.2.0",
                        verify_bin=verifier_bin,
                        trust_anchors_path=anchors_path,
                    )
                    self.assertTrue(
                        any("signature verification failed" in e for e in sig_errs),
                        sig_errs,
                    )
                finally:
                    for ev_file, orig_rec in ev_files:
                        ev_file.write_text(json.dumps(orig_rec, indent=2), encoding="utf-8")

            # Negative control 8 (F2): empty evidence_refs rejected for GA release, allowed for prerelease RC
            with self.subTest("empty_evidence_refs_rejected_for_ga_allowed_for_rc"):
                mut_ga = copy.deepcopy(base_manifest)
                mut_ga["evidence_refs"] = []
                mut_ga_path = art_dir / "mut_empty_ev_ga.json"
                mut_ga_path.write_text(json.dumps(mut_ga, indent=2), encoding="utf-8")
                ga_errs = check_arch_docs.check_candidate_manifest(
                    root,
                    mut_ga_path,
                    artifacts_dir=art_dir,
                    release_version="1.2.0",
                    verify_bin=verifier_bin,
                    trust_anchors_path=anchors_path,
                )
                self.assertTrue(
                    any("`evidence_refs` must be non-empty for final GA release" in e for e in ga_errs),
                    ga_errs,
                )

                mut_rc = copy.deepcopy(base_manifest)
                mut_rc["release_version"] = "1.2.0-rc.1"
                mut_rc["evidence_refs"] = []
                mut_rc_path = art_dir / "mut_empty_ev_rc.json"
                mut_rc_path.write_text(json.dumps(mut_rc, indent=2), encoding="utf-8")
                rc_errs = check_arch_docs.check_candidate_manifest(
                    root,
                    mut_rc_path,
                    artifacts_dir=art_dir,
                    release_version="1.2.0-rc.1",
                    expected_revision=source_tree_sha,
                    verify_bin=verifier_bin,
                    trust_anchors_path=anchors_path,
                )
                self.assertEqual(rc_errs, [], f"Prerelease RC with empty evidence_refs should pass: {rc_errs}")

            # Negative control 9 (F3): --expected-revision mismatch fails closed (CLI + direct)
            with self.subTest("expected_revision_mismatch_fails_cli"):
                wrong_rev = "d" * 40
                out_buf = io.StringIO()
                err_buf = io.StringIO()
                with contextlib.redirect_stdout(out_buf), contextlib.redirect_stderr(err_buf):
                    rc_bad = check_arch_docs.main(
                        [
                            "--repo-root",
                            str(root),
                            "--mode",
                            "release-gate",
                            "--candidate-manifest",
                            str(manifest_path),
                            "--artifacts-dir",
                            str(art_dir),
                            "--expected-revision",
                            wrong_rev,
                            "--trust-anchors",
                            str(anchors_path),
                            "--pqc-verifier",
                            str(verifier_bin),
                        ]
                    )
                self.assertEqual(rc_bad, 1)
                self.assertIn("expected_revision", err_buf.getvalue())

                out_ok = io.StringIO()
                err_ok = io.StringIO()
                with contextlib.redirect_stdout(out_ok), contextlib.redirect_stderr(err_ok):
                    rc_ok = check_arch_docs.main(
                        [
                            "--repo-root",
                            str(root),
                            "--mode",
                            "release-gate",
                            "--candidate-manifest",
                            str(manifest_path),
                            "--artifacts-dir",
                            str(art_dir),
                            "--expected-revision",
                            source_tree_sha,
                            "--trust-anchors",
                            str(anchors_path),
                            "--pqc-verifier",
                            str(verifier_bin),
                        ]
                    )
                self.assertEqual(rc_ok, 0, err_ok.getvalue())

            # Negative control 10 (F4): omitted path without artifacts_dir, null path, null reused_components
            with self.subTest("omitted_path_and_null_field_rejection"):
                mut_no_path = copy.deepcopy(base_manifest)
                del mut_no_path["artifacts"][0]["path"]
                mut_no_path_file = art_dir / "mut_no_path.json"
                mut_no_path_file.write_text(json.dumps(mut_no_path, indent=2), encoding="utf-8")
                # With artifacts_dir provided, omitted path falls back to name and succeeds
                ok_fallback = check_arch_docs.check_candidate_manifest(
                    root,
                    mut_no_path_file,
                    artifacts_dir=art_dir,
                    release_version="1.2.0",
                    expected_revision=source_tree_sha,
                    verify_bin=verifier_bin,
                    trust_anchors_path=anchors_path,
                )
                self.assertEqual(ok_fallback, [], ok_fallback)
                # Without artifacts_dir, omitted path fails closed
                fail_no_dir = check_arch_docs.check_candidate_manifest(
                    root,
                    mut_no_path_file,
                    artifacts_dir=None,
                    release_version="1.2.0",
                    verify_bin=verifier_bin,
                    trust_anchors_path=anchors_path,
                )
                self.assertTrue(
                    any("omits `path`" in e for e in fail_no_dir),
                    fail_no_dir,
                )

                mut_null_path = copy.deepcopy(base_manifest)
                mut_null_path["artifacts"][0]["path"] = None
                mut_null_path_file = art_dir / "mut_null_path.json"
                mut_null_path_file.write_text(json.dumps(mut_null_path, indent=2), encoding="utf-8")
                null_path_errs = check_arch_docs.check_candidate_manifest(
                    root,
                    mut_null_path_file,
                    artifacts_dir=art_dir,
                    release_version="1.2.0",
                    verify_bin=verifier_bin,
                    trust_anchors_path=anchors_path,
                )
                self.assertTrue(
                    any("`path` must be a non-empty string" in e for e in null_path_errs),
                    null_path_errs,
                )

                mut_null_reused = copy.deepcopy(base_manifest)
                mut_null_reused["reused_components"] = None
                mut_null_reused_file = art_dir / "mut_null_reused.json"
                mut_null_reused_file.write_text(json.dumps(mut_null_reused, indent=2), encoding="utf-8")
                null_reused_errs = check_arch_docs.check_candidate_manifest(
                    root,
                    mut_null_reused_file,
                    artifacts_dir=art_dir,
                    release_version="1.2.0",
                    verify_bin=verifier_bin,
                    trust_anchors_path=anchors_path,
                )
                self.assertTrue(
                    any("`reused_components` must be an array" in e for e in null_reused_errs),
                    null_reused_errs,
                )

            # Control 11 (F5): governing release line matching (1.2.1 / 1.2.0-rc.1 -> 1.2.0) and reused <= target_rank
            with self.subTest("governing_release_line_and_reused_component_rank"):
                mut_patch = copy.deepcopy(base_manifest)
                mut_patch["release_version"] = "1.2.1"
                mut_patch_file = art_dir / "mut_patch_121.json"
                mut_patch_file.write_text(json.dumps(mut_patch, indent=2), encoding="utf-8")
                patch_errs = check_arch_docs.check_candidate_manifest(
                    root,
                    mut_patch_file,
                    artifacts_dir=art_dir,
                    release_version="1.2.1",
                    expected_revision=source_tree_sha,
                    verify_bin=verifier_bin,
                    trust_anchors_path=anchors_path,
                )
                self.assertEqual(patch_errs, [], f"1.2.1 manifest should accept 1.2.0 governing-line evidence: {patch_errs}")

                ev_200 = build_signed_evidence(
                    req_id="V2.RELEASE",
                    release_revision=source_tree_sha,
                    art_path="ucc-1.2.0.tar.gz",
                    art_bytes=tarball_bytes,
                    target_triple=target_triple,
                    target_release="2.0.0",
                )
                (root / "evidence" / "V2.RELEASE.evidence.json").write_text(
                    json.dumps(ev_200, indent=2), encoding="utf-8"
                )
                mut_v2 = copy.deepcopy(base_manifest)
                mut_v2["release_version"] = "2.0.0"
                mut_v2["evidence_refs"] = ["evidence/V2.RELEASE.evidence.json"]
                # reused_components still points to 1.2.0 evidence (rank 1 <= rank 2)
                mut_v2_file = art_dir / "mut_v2_reused_v12.json"
                mut_v2_file.write_text(json.dumps(mut_v2, indent=2), encoding="utf-8")
                v2_errs = check_arch_docs.check_candidate_manifest(
                    root,
                    mut_v2_file,
                    artifacts_dir=art_dir,
                    release_version="2.0.0",
                    expected_revision=source_tree_sha,
                    verify_bin=verifier_bin,
                    trust_anchors_path=anchors_path,
                )
                self.assertEqual(v2_errs, [], f"2.0.0 manifest should accept 1.2.0 reused component evidence: {v2_errs}")

            # Negative control 12 (R6): consistent tested_source_tree_sha mutation and component_digest
            # mutation/deletion without re-signing MUST fail hybrid signature verification.
            with self.subTest("consistent_tested_source_tree_sha_and_component_digest_fail_signature"):
                new_source_sha = "e" * 40
                mut_sha_manifest = copy.deepcopy(base_manifest)
                mut_sha_manifest["source_tree_sha"] = new_source_sha
                mut_sha_manifest["evidence_refs"] = ["evidence/STAND.TIER2.evidence.json"]
                mut_sha_path = art_dir / "mut_consistent_tested_sha.json"
                mut_sha_path.write_text(json.dumps(mut_sha_manifest, indent=2), encoding="utf-8")

                ev_post_path = root / "evidence" / "STAND.TIER2.evidence.json"
                try:
                    tampered_post = copy.deepcopy(ev_post)
                    tampered_post["tested_source_tree_sha"] = new_source_sha
                    ev_post_path.write_text(json.dumps(tampered_post, indent=2), encoding="utf-8")
                    tested_sha_sig_errs = check_arch_docs.check_candidate_manifest(
                        root,
                        mut_sha_path,
                        artifacts_dir=art_dir,
                        release_version="1.2.0",
                        verify_bin=verifier_bin,
                        trust_anchors_path=anchors_path,
                    )
                    self.assertTrue(
                        any(
                            "signature verification failed" in e and "STAND.TIER2" in e
                            for e in tested_sha_sig_errs
                        ),
                        tested_sha_sig_errs,
                    )
                finally:
                    ev_post_path.write_text(json.dumps(ev_post, indent=2), encoding="utf-8")

                ev_comp = build_signed_evidence(
                    req_id="M16.COMP",
                    release_revision=source_tree_sha,
                    art_path="ucc-1.2.0.tar.gz",
                    art_bytes=tarball_bytes,
                    target_triple=target_triple,
                    component_digest=tarball_sha,
                )
                ev_comp_path = root / "evidence" / "M16.COMP.evidence.json"
                mut_comp_manifest = copy.deepcopy(base_manifest)
                mut_comp_manifest["evidence_refs"] = ["evidence/M16.COMP.evidence.json"]
                mut_comp_path = art_dir / "mut_comp_digest_sig.json"
                mut_comp_path.write_text(json.dumps(mut_comp_manifest, indent=2), encoding="utf-8")
                try:
                    ev_comp_path.write_text(json.dumps(ev_comp, indent=2), encoding="utf-8")
                    comp_ok_errs = check_arch_docs.check_candidate_manifest(
                        root,
                        mut_comp_path,
                        artifacts_dir=art_dir,
                        release_version="1.2.0",
                        expected_revision=source_tree_sha,
                        verify_bin=verifier_bin,
                        trust_anchors_path=anchors_path,
                    )
                    self.assertEqual(comp_ok_errs, [], f"Baseline signed component_digest evidence should pass: {comp_ok_errs}")

                    tampered_comp_mut = copy.deepcopy(ev_comp)
                    tampered_comp_mut["component_digest"] = "1" * 64
                    ev_comp_path.write_text(json.dumps(tampered_comp_mut, indent=2), encoding="utf-8")
                    comp_mut_errs = check_arch_docs.check_candidate_manifest(
                        root,
                        mut_comp_path,
                        artifacts_dir=art_dir,
                        release_version="1.2.0",
                        verify_bin=verifier_bin,
                        trust_anchors_path=anchors_path,
                    )
                    self.assertTrue(
                        any(
                            "signature verification failed" in e and "M16.COMP" in e
                            for e in comp_mut_errs
                        ),
                        comp_mut_errs,
                    )

                    tampered_comp_del = copy.deepcopy(ev_comp)
                    del tampered_comp_del["component_digest"]
                    ev_comp_path.write_text(json.dumps(tampered_comp_del, indent=2), encoding="utf-8")
                    comp_del_errs = check_arch_docs.check_candidate_manifest(
                        root,
                        mut_comp_path,
                        artifacts_dir=art_dir,
                        release_version="1.2.0",
                        verify_bin=verifier_bin,
                        trust_anchors_path=anchors_path,
                    )
                    self.assertTrue(
                        any(
                            "signature verification failed" in e and "M16.COMP" in e
                            for e in comp_del_errs
                        ),
                        comp_del_errs,
                    )
                finally:
                    if ev_comp_path.exists():
                        ev_comp_path.unlink()

            # Negative control 13 (R6): reverse RELEASE_ORDER rejection
            # 1.2.0 manifest rejects 2.0.0 reused component (rank 2 > rank 1), and
            # 2.0.0 manifest rejects 1.2.0 direct evidence_refs entry.
            with self.subTest("reverse_release_order_rejection"):
                ev_reused_v2 = build_signed_evidence(
                    req_id="STAND.DRIVER.V2",
                    release_revision=reused_source_sha,
                    art_path="evidence/artifacts/uwcc_driver_report.json",
                    art_bytes=reused_driver_bytes,
                    target_triple=target_triple,
                    component_digest=reused_digest,
                    target_release="2.0.0",
                    workflow="local-driver-in-vm-attestation",
                )
                ev_reused_v2_path = root / "evidence" / "STAND.DRIVER.V2.evidence.json"
                ev_reused_v2_path.write_text(json.dumps(ev_reused_v2, indent=2), encoding="utf-8")

                mut_v12_reused_v2 = copy.deepcopy(base_manifest)
                mut_v12_reused_v2["reused_components"][0]["evidence_ref"] = (
                    "evidence/STAND.DRIVER.V2.evidence.json"
                )
                mut_v12_reused_v2_path = art_dir / "mut_v12_reused_v2.json"
                mut_v12_reused_v2_path.write_text(
                    json.dumps(mut_v12_reused_v2, indent=2), encoding="utf-8"
                )
                rev_reused_errs = check_arch_docs.check_candidate_manifest(
                    root,
                    mut_v12_reused_v2_path,
                    artifacts_dir=art_dir,
                    release_version="1.2.0",
                    verify_bin=verifier_bin,
                    trust_anchors_path=anchors_path,
                )
                self.assertTrue(
                    any(
                        "target_release" in e and "2.0.0" in e and "1.2.0" in e
                        for e in rev_reused_errs
                    ),
                    rev_reused_errs,
                )

                mut_v2_direct_v12 = copy.deepcopy(base_manifest)
                mut_v2_direct_v12["release_version"] = "2.0.0"
                mut_v2_direct_v12["evidence_refs"] = ["evidence/M16.CORE.evidence.json"]
                mut_v2_direct_v12_path = art_dir / "mut_v2_direct_v12.json"
                mut_v2_direct_v12_path.write_text(
                    json.dumps(mut_v2_direct_v12, indent=2), encoding="utf-8"
                )
                rev_direct_errs = check_arch_docs.check_candidate_manifest(
                    root,
                    mut_v2_direct_v12_path,
                    artifacts_dir=art_dir,
                    release_version="2.0.0",
                    verify_bin=verifier_bin,
                    trust_anchors_path=anchors_path,
                )
                self.assertTrue(
                    any(
                        "target_release" in e and "1.2.0" in e and "2.0.0" in e
                        for e in rev_direct_errs
                    ),
                    rev_direct_errs,
                )


    def test_f23_exact_head_rejects_head_minus_one_and_outside_evidence_prefix(self) -> None:
        # 1. _extract_signed_evidence_rel MUST require the `evidence/` prefix (F-23)
        self.assertEqual(
            check_arch_docs._extract_signed_evidence_rel("evidence/STAND.TIER2.evidence.json"),
            "evidence/STAND.TIER2.evidence.json",
        )
        self.assertEqual(
            check_arch_docs._extract_signed_evidence_rel("evidence:evidence/STAND.TIER2.evidence.json"),
            "evidence/STAND.TIER2.evidence.json",
        )
        for bad_ev in (
            "STAND.TIER2.evidence.json",
            "artifacts/STAND.TIER2.evidence.json",
            "evidence:artifacts/STAND.TIER2.evidence.json",
            "other/REQ.evidence.json",
        ):
            self.assertIsNone(
                check_arch_docs._extract_signed_evidence_rel(bad_ev),
                f"Path outside evidence/ must be rejected: {bad_ev}",
            )

        # 2. Live evidence/STAND.DRIVER.evidence.json & STAND.TIER2.evidence.json remain valid
        #    with updated evidence/trust_anchors.json when their exact revision is passed.
        verifier_bin = self._resolve_ucc_e6_verify_bin()
        live_anchors, live_ta_errs = check_arch_docs._load_trust_anchors(
            REPO_ROOT / check_arch_docs.TRUST_ANCHORS_REL
        )
        self.assertEqual(live_ta_errs, [], live_ta_errs)
        for req_id, ev_rel in (
            ("STAND.DRIVER", "evidence/STAND.DRIVER.evidence.json"),
            ("STAND.TIER2", "evidence/STAND.TIER2.evidence.json"),
        ):
            rec = json.loads((REPO_ROOT / ev_rel).read_text(encoding="utf-8"))
            rev = rec.get("tested_source_tree_sha") or rec["release_revision"]
            errs_live = check_arch_docs._verify_signed_evidence_record(
                req_id=req_id,
                req_rank=1,
                target_release="1.2.0",
                target_rank=1,
                evidence_rel=ev_rel,
                repo_root=REPO_ROOT,
                anchors=live_anchors,
                expected_revision=rev,
                has_git=True,
                git_cache={},
                pqc_verifier_bin=verifier_bin,
                verify_signature=(verifier_bin is not None),
            )
            self.assertEqual(errs_live, [], f"Live {ev_rel} failed with explicit rev {rev}: {errs_live}")

        # 3. Git repo with 2 commits (HEAD~1 and HEAD): without --expected-revision,
        #    evidence signed on HEAD~1 MUST be rejected (no silent is-ancestor fallback),
        #    while evidence signed on exact HEAD MUST pass.
        ed_pk = "11" * 32
        ml_pk = "22" * 2592
        fp = check_arch_docs.compute_hybrid_key_fingerprint(ed_pk, ml_pk)
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td) / "git_head_repo"
            ev_dir = repo / "evidence"
            ev_dir.mkdir(parents=True)
            art_bytes = b"exact-head-artifact\n"
            (ev_dir / "art.log").write_bytes(art_bytes)
            art_sha = hashlib.sha256(art_bytes).hexdigest()
            (ev_dir / "trust_anchors.json").write_text(
                json.dumps(
                    {
                        "schema_version": 3,
                        "registry_epoch": 1,
                        "trust_floor_epoch": 1,
                        "signers": [
                            {
                                "key_id": "signer-head",
                                "algorithm": "hybrid-ed25519-ml-dsa-87",
                                "ed25519_public_key_hex": ed_pk,
                                "ml_dsa_87_public_key_hex": ml_pk,
                                "key_fingerprint_sha256": fp,
                                "status": "active",
                                "created_at_epoch": 1,
                                "expires_at_epoch": 1000,
                                "allowed_workflows": ["ci.yml"],
                            }
                        ],
                    }
                ),
                encoding="utf-8",
            )
            clean_env = check_arch_docs._clean_git_env()
            subprocess.run(["git", "init", "-q", str(repo)], env=clean_env, check=True)
            subprocess.run(["git", "-C", str(repo), "config", "user.email", "t@example.com"], env=clean_env, check=True)
            subprocess.run(["git", "-C", str(repo), "config", "user.name", "T"], env=clean_env, check=True)
            subprocess.run(["git", "-C", str(repo), "add", "."], env=clean_env, check=True)
            subprocess.run(["git", "-C", str(repo), "commit", "-q", "-m", "c1"], env=clean_env, check=True)
            rev_parent = subprocess.check_output(
                ["git", "-C", str(repo), "rev-parse", "HEAD"], env=clean_env, text=True
            ).strip()

            (repo / "extra.txt").write_text("commit 2\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(repo), "add", "extra.txt"], env=clean_env, check=True)
            subprocess.run(["git", "-C", str(repo), "commit", "-q", "-m", "c2"], env=clean_env, check=True)
            rev_head = subprocess.check_output(
                ["git", "-C", str(repo), "rev-parse", "HEAD"], env=clean_env, text=True
            ).strip()
            self.assertNotEqual(rev_parent, rev_head)

            def write_ev(filename: str, rev: str) -> None:
                (ev_dir / filename).write_text(
                    json.dumps(
                        {
                            "schema_version": 3,
                            "requirement_id": "M16.CORE",
                            "target_release": "1.2.0",
                            "workflow": "ci.yml",
                            "status": "passed",
                            "release_revision": rev,
                            "artifact_path": "evidence/art.log",
                            "artifact_sha256": art_sha,
                            "signer_key_id": "signer-head",
                            "signature_algorithm": "hybrid-ed25519-ml-dsa-87",
                            "ed25519_signature_hex": "33" * 64,
                            "ml_dsa_87_signature_hex": "44" * 4627,
                        }
                    ),
                    encoding="utf-8",
                )

            write_ev("parent.evidence.json", rev_parent)
            write_ev("head.evidence.json", rev_head)
            (repo / "outside.evidence.json").write_text((ev_dir / "head.evidence.json").read_text(encoding="utf-8"), encoding="utf-8")

            toml_parent = {
                "requirement": [
                    {
                        "id": "M16.CORE",
                        "release": "1.2.0",
                        "status": "verified",
                        "evidence_status": "verified",
                        "evidence": ["evidence/parent.evidence.json"],
                    }
                ]
            }
            toml_head = {
                "requirement": [
                    {
                        "id": "M16.CORE",
                        "release": "1.2.0",
                        "status": "verified",
                        "evidence_status": "verified",
                        "evidence": ["evidence/head.evidence.json"],
                    }
                ]
            }
            toml_outside = {
                "requirement": [
                    {
                        "id": "M16.CORE",
                        "release": "1.2.0",
                        "status": "verified",
                        "evidence_status": "verified",
                        "evidence": ["outside.evidence.json"],
                    }
                ]
            }

            with mock.patch.object(
                check_arch_docs, "_verify_hybrid_pqc_signature_detailed", return_value=(True, None)
            ):
                errs_parent = check_arch_docs.check_release_evidence_gate(
                    toml_parent, "1.2.0", repo_root=repo, expected_revision=None
                )
                self.assertTrue(
                    any("!= Git HEAD" in e for e in errs_parent),
                    f"HEAD~1 without --expected-revision MUST be rejected, got: {errs_parent}",
                )

                errs_head = check_arch_docs.check_release_evidence_gate(
                    toml_head, "1.2.0", repo_root=repo, expected_revision=None
                )
                self.assertEqual(errs_head, [], f"Exact HEAD without --expected-revision must pass: {errs_head}")

                errs_outside = check_arch_docs.check_release_evidence_gate(
                    toml_outside, "1.2.0", repo_root=repo, expected_revision=rev_head
                )
                self.assertTrue(
                    any("unverified or non-signed evidence entry rejected" in e for e in errs_outside),
                    f"Evidence outside evidence/ must be rejected, got: {errs_outside}",
                )

    def test_f25_trust_anchors_lifecycle_governance(self) -> None:
        ed_pk = "aa" * 32
        ml_pk = "bb" * 2592
        fp = check_arch_docs.compute_hybrid_key_fingerprint(ed_pk, ml_pk)
        base_signer = {
            "key_id": "signer-gov",
            "algorithm": "hybrid-ed25519-ml-dsa-87",
            "ed25519_public_key_hex": ed_pk,
            "ml_dsa_87_public_key_hex": ml_pk,
            "key_fingerprint_sha256": fp,
            "status": "active",
            "created_at_epoch": 1,
            "expires_at_epoch": 100,
            "allowed_workflows": ["ci.yml"],
        }

        with tempfile.TemporaryDirectory() as td:
            ta_path = Path(td) / "trust_anchors.json"

            # Rollback: registry_epoch < trust_floor_epoch rejected fail-closed
            with self.subTest("rollback_registry_epoch_lt_trust_floor"):
                ta_path.write_text(
                    json.dumps(
                        {
                            "schema_version": 3,
                            "registry_epoch": 5,
                            "trust_floor_epoch": 6,
                            "signers": [base_signer],
                        }
                    ),
                    encoding="utf-8",
                )
                anchors, errs = check_arch_docs._load_trust_anchors(ta_path)
                self.assertEqual(anchors, {})
                self.assertTrue(any("rollback rejected" in e for e in errs), errs)

            # Boolean epochs rejected (bool is subclass of int in Python)
            with self.subTest("boolean_epoch_rejected"):
                ta_path.write_text(
                    json.dumps(
                        {
                            "schema_version": 3,
                            "registry_epoch": True,
                            "trust_floor_epoch": 1,
                            "signers": [base_signer],
                        }
                    ),
                    encoding="utf-8",
                )
                anchors, errs = check_arch_docs._load_trust_anchors(ta_path)
                self.assertEqual(anchors, {})
                self.assertTrue(any("registry_epoch" in e for e in errs), errs)

            # Expired key: registry_epoch > expires_at_epoch rejected
            with self.subTest("expired_signer_rejected"):
                ta_path.write_text(
                    json.dumps(
                        {
                            "schema_version": 3,
                            "registry_epoch": 101,
                            "trust_floor_epoch": 1,
                            "signers": [base_signer],
                        }
                    ),
                    encoding="utf-8",
                )
                anchors, errs = check_arch_docs._load_trust_anchors(ta_path)
                self.assertEqual(anchors, {})
                self.assertTrue(any("expired" in e for e in errs), errs)

            # created_at_epoch > expires_at_epoch rejected
            with self.subTest("created_gt_expires_rejected"):
                ta_path.write_text(
                    json.dumps(
                        {
                            "schema_version": 3,
                            "registry_epoch": 10,
                            "trust_floor_epoch": 1,
                            "signers": [{**base_signer, "created_at_epoch": 20, "expires_at_epoch": 10}],
                        }
                    ),
                    encoding="utf-8",
                )
                anchors, errs = check_arch_docs._load_trust_anchors(ta_path)
                self.assertEqual(anchors, {})
                self.assertTrue(any("created_at_epoch" in e and "expires_at_epoch" in e for e in errs), errs)

            # Revoked signer without revoked_at_epoch rejected
            with self.subTest("revoked_missing_revoked_at_epoch"):
                ta_path.write_text(
                    json.dumps(
                        {
                            "schema_version": 3,
                            "registry_epoch": 10,
                            "trust_floor_epoch": 1,
                            "signers": [{**base_signer, "status": "revoked"}],
                        }
                    ),
                    encoding="utf-8",
                )
                anchors, errs = check_arch_docs._load_trust_anchors(ta_path)
                self.assertEqual(anchors, {})
                self.assertTrue(any("revoked_at_epoch" in e for e in errs), errs)

            # Revoked signer with valid revoked_at_epoch loads cleanly (even if expired)
            with self.subTest("revoked_valid_loads_and_rejects_signatures"):
                ta_path.write_text(
                    json.dumps(
                        {
                            "schema_version": 3,
                            "registry_epoch": 200,
                            "trust_floor_epoch": 10,
                            "signers": [{**base_signer, "status": "revoked", "revoked_at_epoch": 5}],
                        }
                    ),
                    encoding="utf-8",
                )
                anchors, errs = check_arch_docs._load_trust_anchors(ta_path)
                self.assertEqual(errs, [], errs)
                self.assertIn("signer-gov", anchors)

    def test_f50_rc_gate_and_hashed_suite_report_binding(self) -> None:
        verifier_bin = self._require_ucc_e6_verify_bin()
        ed_seed = "66" * 32
        ml_seed = "d8" * 32
        probe = self._sign_hybrid_via_cli(verifier_bin, ed_seed, ml_seed, b"rc-probe")
        ed_pub = probe["ed25519_public_key_hex"]
        ml_pub = probe["ml_dsa_87_public_key_hex"]
        fp_hex = probe["key_fingerprint_sha256"]
        rev_sha = "1" * 40
        target_triple = "x86_64-unknown-linux-gnu"

        with tempfile.TemporaryDirectory() as td:
            root = Path(td) / "repo"
            _copy_minimal_repo_fixture(root)
            import re

            req_path = root / "docs" / "architecture" / "REQUIREMENTS_TRACEABILITY.toml"
            req_text = req_path.read_text(encoding="utf-8")
            req_text = re.sub(r'(?m)^(\s*evidence_status\s*=\s*)"verified"', r'\1"pending"', req_text)
            req_text = re.sub(r'(?m)^(\s*status\s*=\s*)"verified"', r'\1"open"', req_text)
            req_text = re.sub(r'(?ms)^(\s*evidence\s*=\s*)\[[^\]]*\]', r'\1[]', req_text)
            req_path.write_text(req_text, encoding="utf-8")
            art_dir = Path(td) / "dist"
            art_dir.mkdir(parents=True)

            repo_ta_doc = json.loads((root / "evidence" / "trust_anchors.json").read_text(encoding="utf-8"))
            anchors_doc = {
                "schema_version": 3,
                "registry_epoch": max(1, int(repo_ta_doc.get("registry_epoch", 1))),
                "trust_floor_epoch": int(repo_ta_doc.get("trust_floor_epoch", 1)),
                "signers": [
                    *repo_ta_doc.get("signers", []),
                    {
                        "key_id": "rc-signer-v3",
                        "algorithm": "hybrid-ed25519-ml-dsa-87",
                        "status": "active",
                        "created_at_epoch": 1,
                        "expires_at_epoch": 1000,
                        "ed25519_public_key_hex": ed_pub,
                        "ml_dsa_87_public_key_hex": ml_pub,
                        "key_fingerprint_sha256": fp_hex,
                        "allowed_workflows": [".github/workflows/release.yml"],
                    }
                ],
            }
            anchors_path = Path(td) / "rc_trust_anchors.json"
            anchors_path.write_text(json.dumps(anchors_doc, indent=2), encoding="utf-8")

            bin_bytes = b"RC-BINARY-BYTES\n"
            (art_dir / "uccd").write_bytes(bin_bytes)
            bin_sha = hashlib.sha256(bin_bytes).hexdigest()

            report_doc = {
                "schema_version": 1,
                "suites": [
                    {"name": "workspace-tests", "passed": 50, "failed": 0, "skipped": 0},
                ],
            }
            report_bytes = (json.dumps(report_doc, indent=2) + "\n").encode("utf-8")
            (art_dir / "verify-suite-counts.json").write_bytes(report_bytes)
            report_sha = hashlib.sha256(report_bytes).hexdigest()

            ev_rec = {
                "schema_version": 3,
                "requirement_id": "STAND.MODE-C",
                "target_release": "1.2.0",
                "workflow": ".github/workflows/release.yml",
                "status": "passed",
                "release_revision": rev_sha,
                "artifact_path": "uccd",
                "artifact_sha256": bin_sha,
                "target_triple": target_triple,
                "signer_key_id": "rc-signer-v3",
                "signature_algorithm": "hybrid-ed25519-ml-dsa-87",
            }
            sig = self._sign_hybrid_via_cli(
                verifier_bin, ed_seed, ml_seed, check_arch_docs.canonical_evidence_payload(ev_rec)
            )
            ev_rec["ed25519_signature_hex"] = sig["ed25519_signature_hex"]
            ev_rec["ml_dsa_87_signature_hex"] = sig["ml_dsa_87_signature_hex"]
            (root / "evidence" / "STAND.MODE-C.evidence.json").write_text(
                json.dumps(ev_rec, indent=2), encoding="utf-8"
            )

            rc_manifest = {
                "schema_version": 1,
                "release_version": "1.2.0-rc.1",
                "source_tree_sha": rev_sha,
                "target_triple": target_triple,
                "features": ["default"],
                "toolchain": {"rust": "rustc 1.99.1", "cmake_build_type": "RelWithDebInfo"},
                "artifacts": [
                    {"name": "uccd", "kind": "binary", "target": target_triple, "sha256": bin_sha, "path": "uccd"},
                    {
                        "name": "verify-suite-counts.json",
                        "kind": "report",
                        "target": target_triple,
                        "sha256": report_sha,
                        "path": "verify-suite-counts.json",
                    },
                ],
                "required_suites": [
                    {
                        "suite": "workspace-tests",
                        "executable": "cargo test --workspace",
                        "runner": "ubuntu-24.04",
                        "passed": 50,
                        "failed": 0,
                        "skipped": 0,
                        "skip_reasons": [],
                    }
                ],
                "suite_report_path": "verify-suite-counts.json",
                "evidence_refs": ["evidence/STAND.MODE-C.evidence.json"],
            }
            manifest_path = art_dir / "candidate-manifest.json"
            manifest_path.write_text(json.dumps(rc_manifest, indent=2), encoding="utf-8")

            # Positive CLI: --mode auto --release-version 1.2.0-rc.1 routes to rc-gate and passes
            out_buf, err_buf = io.StringIO(), io.StringIO()
            with contextlib.redirect_stdout(out_buf), contextlib.redirect_stderr(err_buf):
                rc_code = check_arch_docs.main(
                    [
                        "--repo-root", str(root),
                        "--mode", "auto",
                        "--release-version", "1.2.0-rc.1",
                        "--candidate-manifest", str(manifest_path),
                        "--artifacts-dir", str(art_dir),
                        "--expected-revision", rev_sha,
                        "--trust-anchors", str(anchors_path),
                        "--pqc-verifier", str(verifier_bin),
                    ]
                )
            self.assertEqual(rc_code, 0, err_buf.getvalue())
            self.assertIn("RC gate", out_buf.getvalue())

            # Positive CLI: explicit --mode rc-gate passes
            out_buf2, err_buf2 = io.StringIO(), io.StringIO()
            with contextlib.redirect_stdout(out_buf2), contextlib.redirect_stderr(err_buf2):
                rc_code2 = check_arch_docs.main(
                    [
                        "--repo-root", str(root),
                        "--mode", "rc-gate",
                        "--candidate-manifest", str(manifest_path),
                        "--artifacts-dir", str(art_dir),
                        "--expected-revision", rev_sha,
                        "--trust-anchors", str(anchors_path),
                        "--pqc-verifier", str(verifier_bin),
                    ]
                )
            self.assertEqual(rc_code2, 0, err_buf2.getvalue())

            # Negative: missing suite_report_path in rc-gate rejected
            with self.subTest("rc_gate_missing_suite_report_path"):
                mut = copy.deepcopy(rc_manifest)
                del mut["suite_report_path"]
                p = art_dir / "no_srp.json"
                p.write_text(json.dumps(mut), encoding="utf-8")
                errs = check_arch_docs.check_candidate_manifest(
                    root, p, artifacts_dir=art_dir, release_version="1.2.0-rc.1",
                    expected_revision=rev_sha, verify_bin=verifier_bin,
                    trust_anchors_path=anchors_path, gate_mode="rc-gate",
                )
                self.assertTrue(any("missing required `suite_report_path`" in e for e in errs), errs)

            # Negative: suite counts mismatch against hashed suite report rejected
            with self.subTest("suite_counts_mismatch_against_report"):
                mut = copy.deepcopy(rc_manifest)
                mut["required_suites"][0]["passed"] = 99
                p = art_dir / "mismatch_srp.json"
                p.write_text(json.dumps(mut), encoding="utf-8")
                errs = check_arch_docs.check_candidate_manifest(
                    root, p, artifacts_dir=art_dir, release_version="1.2.0-rc.1",
                    expected_revision=rev_sha, verify_bin=verifier_bin,
                    trust_anchors_path=anchors_path, gate_mode="rc-gate",
                )
                self.assertTrue(any("counts mismatch against hashed suite report" in e for e in errs), errs)

            # Negative: suite_report_path not listed in artifacts[] rejected
            with self.subTest("suite_report_not_in_artifacts"):
                mut = copy.deepcopy(rc_manifest)
                mut["artifacts"] = [mut["artifacts"][0]]
                p = art_dir / "unhashed_srp.json"
                p.write_text(json.dumps(mut), encoding="utf-8")
                errs = check_arch_docs.check_candidate_manifest(
                    root, p, artifacts_dir=art_dir, release_version="1.2.0-rc.1",
                    expected_revision=rev_sha, verify_bin=verifier_bin,
                    trust_anchors_path=anchors_path, gate_mode="rc-gate",
                )
                self.assertTrue(any("must be listed in `artifacts` with a verified SHA-256" in e for e in errs), errs)

            # Negative: tampered signature in rc-gate evidence_refs rejected
            with self.subTest("rc_gate_rejects_bad_evidence_signature"):
                bad_ev = copy.deepcopy(ev_rec)
                bad_ev["ed25519_signature_hex"] = "00" * 64
                (root / "evidence" / "STAND.MODE-C.evidence.json").write_text(json.dumps(bad_ev), encoding="utf-8")
                try:
                    errs = check_arch_docs.check_candidate_manifest(
                        root, manifest_path, artifacts_dir=art_dir, release_version="1.2.0-rc.1",
                        expected_revision=rev_sha, verify_bin=verifier_bin,
                        trust_anchors_path=anchors_path, gate_mode="rc-gate",
                    )
                    self.assertTrue(any("signature verification failed" in e for e in errs), errs)
                finally:
                    (root / "evidence" / "STAND.MODE-C.evidence.json").write_text(json.dumps(ev_rec), encoding="utf-8")

    def test_round17_r6_r10_and_round16_hardening_regressions(self) -> None:
        ed_pk = "aa" * 32
        ml_pk = "bb" * 2592
        fp = check_arch_docs.compute_hybrid_key_fingerprint(ed_pk, ml_pk)
        src_sha = "a" * 40
        post_sha = "b" * 40
        target_triple = "x86_64-unknown-linux-gnu"

        with tempfile.TemporaryDirectory() as td:
            root = Path(td) / "repo"
            art_dir = Path(td) / "dist"
            (root / "evidence").mkdir(parents=True)
            (root / "stage" / "share" / "doc" / "ucc").mkdir(parents=True)
            art_dir.mkdir(parents=True)

            anchors_doc = {
                "schema_version": 3,
                "registry_epoch": 1,
                "trust_floor_epoch": 1,
                "signers": [
                    {
                        "key_id": "s1",
                        "algorithm": "hybrid-ed25519-ml-dsa-87",
                        "status": "active",
                        "created_at_epoch": 1,
                        "expires_at_epoch": 1000,
                        "ed25519_public_key_hex": ed_pk,
                        "ml_dsa_87_public_key_hex": ml_pk,
                        "key_fingerprint_sha256": fp,
                        "allowed_workflows": ["ci.yml"],
                    }
                ],
            }
            anchors_path = root / "evidence" / "trust_anchors.json"
            anchors_path.write_text(json.dumps(anchors_doc), encoding="utf-8")
            anchors, a_errs = check_arch_docs._load_trust_anchors(anchors_path)
            self.assertEqual(a_errs, [], a_errs)

            root_pkg_bytes = b"ROOT-PKGBUILD\n"
            dist_pkg_bytes = b"DIST-PKGBUILD\n"
            nested_manifest_bytes = b"NESTED-RELEASE-MANIFEST\n"
            top_manifest_bytes = b"TOP-RELEASE-MANIFEST\n"
            (root / "PKGBUILD").write_bytes(root_pkg_bytes)
            (art_dir / "PKGBUILD").write_bytes(dist_pkg_bytes)
            (root / "stage" / "share" / "doc" / "ucc" / "RELEASE_MANIFEST.json").write_bytes(nested_manifest_bytes)
            (art_dir / "RELEASE_MANIFEST.json").write_bytes(top_manifest_bytes)

            root_pkg_sha = hashlib.sha256(root_pkg_bytes).hexdigest()
            dist_pkg_sha = hashlib.sha256(dist_pkg_bytes).hexdigest()
            nested_sha = hashlib.sha256(nested_manifest_bytes).hexdigest()
            top_sha = hashlib.sha256(top_manifest_bytes).hexdigest()

            def write_ev(name: str, **overrides) -> str:
                rec = {
                    "schema_version": 3,
                    "requirement_id": "M16.CORE",
                    "target_release": "1.2.0",
                    "workflow": "ci.yml",
                    "status": "passed",
                    "release_revision": src_sha,
                    "artifact_path": "PKGBUILD",
                    "artifact_sha256": dist_pkg_sha,
                    "target_triple": target_triple,
                    "signer_key_id": "s1",
                    "signature_algorithm": "hybrid-ed25519-ml-dsa-87",
                    "ed25519_signature_hex": "33" * 64,
                    "ml_dsa_87_signature_hex": "44" * 4627,
                }
                rec.update(overrides)
                rel = f"evidence/{name}.evidence.json"
                (root / rel).write_text(json.dumps(rec), encoding="utf-8")
                return rel

            with mock.patch.object(
                check_arch_docs, "_verify_hybrid_pqc_signature_detailed", return_value=(True, None)
            ):
                # 1. Future SemVer version (1.2.1 and 1.3.0) MUST be rejected for 1.2.0 reused component
                for future_ver in ("1.2.1", "1.3.0"):
                    with self.subTest(f"future_semver_rejected_{future_ver}"):
                        ev_rel = write_ev(f"future_{future_ver}", target_release=future_ver)
                        errs = check_arch_docs._verify_candidate_evidence_ref(
                            label="reused",
                            evidence_rel=ev_rel,
                            repo_root=root,
                            artifacts_dir=art_dir,
                            anchors=anchors,
                            expected_release_version="1.2.0",
                            expected_source_tree_sha=src_sha,
                            expected_target_triple=target_triple,
                            allow_earlier_release_line=True,
                        )
                        self.assertTrue(
                            any("target_release" in e and future_ver in e for e in errs),
                            f"Future version {future_ver} must be rejected for 1.2.0: {errs}",
                        )

                # 2. Explicit JSON null in tested_source_tree_sha MUST be rejected in _verify_candidate_evidence_ref
                with self.subTest("null_tested_source_tree_sha_rejected_candidate"):
                    ev_rel = write_ev("null_tested", tested_source_tree_sha=None)
                    errs = check_arch_docs._verify_candidate_evidence_ref(
                        label="candidate",
                        evidence_rel=ev_rel,
                        repo_root=root,
                        artifacts_dir=art_dir,
                        anchors=anchors,
                        expected_release_version="1.2.0",
                        expected_source_tree_sha=src_sha,
                        expected_target_triple=target_triple,
                    )
                    self.assertTrue(any("invalid 40-hex `tested_source_tree_sha`" in e for e in errs), errs)

                # 3. Basename collision Path(art_rel).name MUST NOT match unrelated manifest artifact
                with self.subTest("basename_collision_no_false_match"):
                    ev_rel = write_ev(
                        "nested_manifest",
                        artifact_path="stage/share/doc/ucc/RELEASE_MANIFEST.json",
                        artifact_sha256=nested_sha,
                    )
                    art_by_rel = {"RELEASE_MANIFEST.json": {"name": "RELEASE_MANIFEST.json", "sha256": top_sha}}
                    art_by_name = {"RELEASE_MANIFEST.json": {"name": "RELEASE_MANIFEST.json", "sha256": top_sha}}
                    errs = check_arch_docs._verify_candidate_evidence_ref(
                        label="candidate",
                        evidence_rel=ev_rel,
                        repo_root=root,
                        artifacts_dir=art_dir,
                        anchors=anchors,
                        expected_release_version="1.2.0",
                        expected_source_tree_sha=src_sha,
                        expected_target_triple=target_triple,
                        artifact_by_rel=art_by_rel,
                        artifact_by_name=art_by_name,
                    )
                    self.assertEqual(
                        errs,
                        [],
                        f"Nested path must resolve to exact repo file without basename collision against dist/RELEASE_MANIFEST.json: {errs}",
                    )

                # 4. Normalized duplicate artifact paths ("PKGBUILD" vs "./PKGBUILD") rejected
                with self.subTest("normalized_duplicate_artifact_paths"):
                    rep_doc = {"schema_version": 1, "suites": [{"name": "s", "passed": 1, "failed": 0, "skipped": 0}]}
                    rep_bytes = json.dumps(rep_doc).encode("utf-8")
                    (art_dir / "rep.json").write_bytes(rep_bytes)
                    rep_sha = hashlib.sha256(rep_bytes).hexdigest()
                    dup_manifest = {
                        "schema_version": 1,
                        "release_version": "1.2.0-rc.1",
                        "source_tree_sha": src_sha,
                        "target_triple": target_triple,
                        "features": [],
                        "toolchain": {"rust": "rustc 1.99.1", "cmake_build_type": "Release"},
                        "artifacts": [
                            {"name": "pkg-a", "kind": "package", "target": target_triple, "sha256": dist_pkg_sha, "path": "PKGBUILD"},
                            {"name": "pkg-b", "kind": "package", "target": target_triple, "sha256": dist_pkg_sha, "path": "./PKGBUILD"},
                            {"name": "rep", "kind": "report", "target": target_triple, "sha256": rep_sha, "path": "rep.json"},
                        ],
                        "required_suites": [
                            {"suite": "s", "executable": "cargo test", "runner": "ci", "passed": 1, "failed": 0, "skipped": 0, "skip_reasons": []}
                        ],
                        "suite_report_path": "rep.json",
                        "evidence_refs": [],
                    }
                    dup_path = art_dir / "dup_norm.json"
                    dup_path.write_text(json.dumps(dup_manifest), encoding="utf-8")
                    errs = check_arch_docs.check_candidate_manifest(
                        root, dup_path, artifacts_dir=art_dir, release_version="1.2.0-rc.1",
                        trust_anchors_path=anchors_path, gate_mode="rc-gate",
                    )
                    self.assertTrue(any("duplicate artifact path" in e and "./PKGBUILD" in e for e in errs), errs)

                # 5. Round 16 coverage: tested_source_tree_sha in _verify_signed_evidence_record
                with self.subTest("round16_signed_evidence_tested_source_tree_sha"):
                    ev_ok = write_ev(
                        "r16_tested_ok",
                        release_revision=post_sha,
                        tested_source_tree_sha=src_sha,
                        artifact_path="PKGBUILD",
                        artifact_sha256=root_pkg_sha,
                    )
                    errs_ok = check_arch_docs._verify_signed_evidence_record(
                        req_id="M16.CORE", req_rank=1, target_release="1.2.0", target_rank=1,
                        evidence_rel=ev_ok, repo_root=root, anchors=anchors,
                        expected_revision=src_sha, has_git=False, git_cache={},
                    )
                    self.assertEqual(errs_ok, [], errs_ok)

                    errs_bad = check_arch_docs._verify_signed_evidence_record(
                        req_id="M16.CORE", req_rank=1, target_release="1.2.0", target_rank=1,
                        evidence_rel=ev_ok, repo_root=root, anchors=anchors,
                        expected_revision=post_sha, has_git=False, git_cache={},
                    )
                    self.assertTrue(any("tested_source_tree_sha" in e and "!=" in e for e in errs_bad), errs_bad)

                    ev_null = write_ev(
                        "r16_tested_null",
                        tested_source_tree_sha=None,
                        artifact_path="PKGBUILD",
                        artifact_sha256=root_pkg_sha,
                    )
                    errs_null = check_arch_docs._verify_signed_evidence_record(
                        req_id="M16.CORE", req_rank=1, target_release="1.2.0", target_rank=1,
                        evidence_rel=ev_null, repo_root=root, anchors=anchors,
                        expected_revision=src_sha, has_git=False, git_cache={},
                    )
                    self.assertTrue(any("invalid 40-hex `tested_source_tree_sha`" in e for e in errs_null), errs_null)

                # 6. Round 16 coverage: priority root/PKGBUILD vs art_dir/PKGBUILD
                with self.subTest("round16_root_vs_art_dir_pkgbuild_priority"):
                    # Matched manifest artifact -> prefers art_dir/PKGBUILD
                    ev_dist = write_ev("r16_dist_pkg", artifact_path="PKGBUILD", artifact_sha256=dist_pkg_sha)
                    errs_dist = check_arch_docs._verify_candidate_evidence_ref(
                        label="candidate", evidence_rel=ev_dist, repo_root=root, artifacts_dir=art_dir,
                        anchors=anchors, expected_release_version="1.2.1", expected_source_tree_sha=src_sha,
                        expected_target_triple=target_triple,
                        artifact_by_rel={"PKGBUILD": {"name": "PKGBUILD", "sha256": dist_pkg_sha}},
                        artifact_by_name={"PKGBUILD": {"name": "PKGBUILD", "sha256": dist_pkg_sha}},
                    )
                    self.assertEqual(errs_dist, [], errs_dist)

                    # Unmatched artifact -> prefers root/PKGBUILD
                    ev_root = write_ev("r16_root_pkg", artifact_path="PKGBUILD", artifact_sha256=root_pkg_sha)
                    errs_root = check_arch_docs._verify_candidate_evidence_ref(
                        label="candidate", evidence_rel=ev_root, repo_root=root, artifacts_dir=art_dir,
                        anchors=anchors, expected_release_version="1.2.1", expected_source_tree_sha=src_sha,
                        expected_target_triple=target_triple,
                        artifact_by_rel={}, artifact_by_name={},
                    )
                    self.assertEqual(errs_root, [], errs_root)

    def test_round18_r6_r10_sha1_deadlock_and_hardening_regressions(self) -> None:
        ed_pk = "aa" * 32
        ml_pk = "bb" * 2592
        fp = check_arch_docs.compute_hybrid_key_fingerprint(ed_pk, ml_pk)
        target_triple = "x86_64-unknown-linux-gnu"

        def make_anchors(registry_epoch: int = 10, signers: list[dict] | None = None) -> dict:
            if signers is None:
                signers = [
                    {
                        "key_id": "s1",
                        "algorithm": "hybrid-ed25519-ml-dsa-87",
                        "status": "active",
                        "created_at_epoch": 1,
                        "expires_at_epoch": 1000,
                        "ed25519_public_key_hex": ed_pk,
                        "ml_dsa_87_public_key_hex": ml_pk,
                        "key_fingerprint_sha256": fp,
                        "allowed_workflows": ["ci.yml"],
                    }
                ]
            return {
                "schema_version": 3,
                "registry_epoch": registry_epoch,
                "trust_floor_epoch": 1,
                "signers": signers,
            }

        def make_ev_record(
            rev: str,
            art_path: str,
            art_sha: str,
            *,
            tested_sha: str | None = None,
            target_release: str = "1.2.0",
        ) -> dict:
            rec = {
                "schema_version": 3,
                "requirement_id": "M16.CORE",
                "target_release": target_release,
                "workflow": "ci.yml",
                "status": "passed",
                "release_revision": rev,
                "artifact_path": art_path,
                "artifact_sha256": art_sha,
                "target_triple": target_triple,
                "signer_key_id": "s1",
                "signature_algorithm": "hybrid-ed25519-ml-dsa-87",
                "ed25519_signature_hex": "33" * 64,
                "ml_dsa_87_signature_hex": "44" * 4627,
            }
            if tested_sha is not None:
                rec["tested_source_tree_sha"] = tested_sha
            return rec

        def make_manifest(
            rv: str,
            src_sha: str,
            art_sha: str,
            rep_sha: str,
            *,
            evidence_refs: list[str] | None = None,
            required_suites: list[dict] | None = None,
            include_srp: bool = True,
        ) -> dict:
            m = {
                "schema_version": 1,
                "release_version": rv,
                "source_tree_sha": src_sha,
                "target_triple": target_triple,
                "features": [],
                "toolchain": {"rust": "rustc 1.99.1", "cmake_build_type": "Release"},
                "artifacts": [
                    {"name": "uccd", "kind": "binary", "target": target_triple, "sha256": art_sha, "path": "uccd"},
                    {"name": "rep.json", "kind": "report", "target": target_triple, "sha256": rep_sha, "path": "rep.json"},
                ],
                "required_suites": required_suites
                if required_suites is not None
                else [
                    {
                        "suite": "unit",
                        "executable": "cargo test",
                        "runner": "ci",
                        "passed": 10,
                        "failed": 0,
                        "skipped": 0,
                        "skip_reasons": [],
                    }
                ],
                "evidence_refs": evidence_refs if evidence_refs is not None else [],
            }
            if include_srp:
                m["suite_report_path"] = "rep.json"
            return m

        with tempfile.TemporaryDirectory() as td:
            td_path = Path(td)
            clean_env = check_arch_docs._clean_git_env()

            # --- 1. [P0] SHA-1 fixed-point deadlock: zero-diff-outside-evidence C -> C+1 PASS vs code change C -> C+1 FAIL,
            #             plus out-of-band --evidence-dir exact match ---
            repo = td_path / "git_deadlock_repo"
            (repo / "evidence").mkdir(parents=True)
            (repo / "docs" / "architecture").mkdir(parents=True)
            (repo / "src").mkdir(parents=True)
            art_bytes = b"deadlock-binary\n"
            (repo / "evidence" / "art.bin").write_bytes(art_bytes)
            art_sha = hashlib.sha256(art_bytes).hexdigest()
            (repo / "src" / "main.rs").write_text("fn main() {}\n", encoding="utf-8")
            (repo / "evidence" / "trust_anchors.json").write_text(json.dumps(make_anchors()), encoding="utf-8")
            (repo / "docs" / "architecture" / "REQUIREMENTS_TRACEABILITY.toml").write_text("# v0\n", encoding="utf-8")

            subprocess.run(["git", "init", "-q", str(repo)], env=clean_env, check=True)
            subprocess.run(["git", "-C", str(repo), "config", "user.email", "t@example.com"], env=clean_env, check=True)
            subprocess.run(["git", "-C", str(repo), "config", "user.name", "T"], env=clean_env, check=True)
            subprocess.run(["git", "-C", str(repo), "add", "."], env=clean_env, check=True)
            subprocess.run(["git", "-C", str(repo), "commit", "-q", "-m", "C: tested tree"], env=clean_env, check=True)
            rev_c = subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"], env=clean_env, text=True).strip()

            # Commit C+1: ONLY adds evidence/M16.CORE.evidence.json and updates REQUIREMENTS_TRACEABILITY.toml
            ev_c = make_ev_record(rev_c, "evidence/art.bin", art_sha, tested_sha=rev_c)
            (repo / "evidence" / "M16.CORE.evidence.json").write_text(json.dumps(ev_c), encoding="utf-8")
            (repo / "docs" / "architecture" / "REQUIREMENTS_TRACEABILITY.toml").write_text("# updated with evidence\n", encoding="utf-8")
            subprocess.run(["git", "-C", str(repo), "add", "."], env=clean_env, check=True)
            subprocess.run(["git", "-C", str(repo), "commit", "-q", "-m", "C+1: evidence only"], env=clean_env, check=True)
            rev_c1 = subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"], env=clean_env, text=True).strip()
            self.assertNotEqual(rev_c, rev_c1)

            toml_ev = {
                "requirement": [
                    {
                        "id": "M16.CORE",
                        "release": "1.2.0",
                        "status": "verified",
                        "evidence_status": "verified",
                        "evidence": ["evidence/M16.CORE.evidence.json"],
                    }
                ]
            }

            with mock.patch.object(
                check_arch_docs, "_verify_hybrid_pqc_signature_detailed", return_value=(True, None)
            ):
                with self.subTest("p0_zero_diff_outside_evidence_c_to_c1_passes"):
                    errs_head = check_arch_docs.check_release_evidence_gate(
                        toml_ev, "1.2.0", repo_root=repo, expected_revision=None
                    )
                    self.assertEqual(errs_head, [], errs_head)
                    errs_exp = check_arch_docs.check_release_evidence_gate(
                        toml_ev, "1.2.0", repo_root=repo, expected_revision=rev_c1
                    )
                    self.assertEqual(errs_exp, [], errs_exp)
                    anchors_loaded, a_errs = check_arch_docs._load_trust_anchors(repo / "evidence" / "trust_anchors.json")
                    self.assertEqual(a_errs, [], a_errs)
                    errs_cand = check_arch_docs._verify_candidate_evidence_ref(
                        label="candidate",
                        evidence_rel="evidence/M16.CORE.evidence.json",
                        repo_root=repo,
                        artifacts_dir=None,
                        anchors=anchors_loaded,
                        expected_release_version="1.2.0",
                        expected_source_tree_sha=rev_c1,
                        expected_target_triple=target_triple,
                    )
                    self.assertEqual(errs_cand, [], errs_cand)

                # Commit C+2: modifies code outside evidence/ and REQUIREMENTS_TRACEABILITY.toml -> MUST FAIL
                (repo / "src" / "main.rs").write_text('fn main() { println!("changed"); }\n', encoding="utf-8")
                subprocess.run(["git", "-C", str(repo), "add", "src/main.rs"], env=clean_env, check=True)
                subprocess.run(["git", "-C", str(repo), "commit", "-q", "-m", "C+2: code change"], env=clean_env, check=True)
                rev_c2 = subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"], env=clean_env, text=True).strip()

                with self.subTest("p0_code_change_after_signing_fails_closed"):
                    errs_code = check_arch_docs.check_release_evidence_gate(
                        toml_ev, "1.2.0", repo_root=repo, expected_revision=rev_c2
                    )
                    self.assertTrue(any("tested_source_tree_sha" in e and "!=" in e for e in errs_code), errs_code)
                    errs_code_head = check_arch_docs.check_release_evidence_gate(
                        toml_ev, "1.2.0", repo_root=repo, expected_revision=None
                    )
                    self.assertTrue(any("!= Git HEAD" in e for e in errs_code_head), errs_code_head)
                    errs_cand_code = check_arch_docs._verify_candidate_evidence_ref(
                        label="candidate",
                        evidence_rel="evidence/M16.CORE.evidence.json",
                        repo_root=repo,
                        artifacts_dir=None,
                        anchors=anchors_loaded,
                        expected_release_version="1.2.0",
                        expected_source_tree_sha=rev_c2,
                        expected_target_triple=target_triple,
                    )
                    self.assertTrue(any("tested_source_tree_sha" in e and "!=" in e for e in errs_cand_code), errs_cand_code)

                # Out-of-band --evidence-dir with exact tested_source_tree_sha == rev_c2 PASSES,
                # while out-of-band with ancestor rev_c against rev_c1 FAILS (exact match required out-of-band)
                with self.subTest("p0_out_of_band_evidence_dir_exact_match"):
                    oob_dir = td_path / "oob_evidence"
                    oob_dir.mkdir()
                    ev_oob_c2 = make_ev_record(rev_c2, "evidence/art.bin", art_sha, tested_sha=rev_c2)
                    (oob_dir / "M16.CORE.evidence.json").write_text(json.dumps(ev_oob_c2), encoding="utf-8")
                    errs_oob_ok = check_arch_docs.check_release_evidence_gate(
                        toml_ev, "1.2.0", repo_root=repo, expected_revision=rev_c2, evidence_dir=oob_dir
                    )
                    self.assertEqual(errs_oob_ok, [], errs_oob_ok)

                    ev_oob_c = make_ev_record(rev_c, "evidence/art.bin", art_sha, tested_sha=rev_c)
                    (oob_dir / "M16.CORE.evidence.json").write_text(json.dumps(ev_oob_c), encoding="utf-8")
                    errs_oob_anc = check_arch_docs.check_release_evidence_gate(
                        toml_ev, "1.2.0", repo_root=repo, expected_revision=rev_c1, evidence_dir=oob_dir
                    )
                    self.assertTrue(any("tested_source_tree_sha" in e and "!=" in e for e in errs_oob_anc), errs_oob_anc)

                # --- 2. [P1] release-gate HEAD~1 without --expected-revision rejected in check_candidate_manifest ---
                art_dir = td_path / "dist"
                art_dir.mkdir()
                (art_dir / "uccd").write_bytes(art_bytes)
                rep_doc = {"schema_version": 1, "suites": [{"name": "unit", "passed": 10, "failed": 0, "skipped": 0}]}
                rep_bytes = json.dumps(rep_doc).encode("utf-8")
                (art_dir / "rep.json").write_bytes(rep_bytes)
                rep_sha = hashlib.sha256(rep_bytes).hexdigest()

                with self.subTest("p1_release_gate_rejects_head_minus_1_without_expected_revision"):
                    m_stale = make_manifest("1.2.0", rev_c1, art_sha, rep_sha, evidence_refs=["evidence/M16.CORE.evidence.json"])
                    m_stale_p = art_dir / "m_stale.json"
                    m_stale_p.write_text(json.dumps(m_stale), encoding="utf-8")
                    errs_stale = check_arch_docs.check_candidate_manifest(
                        repo,
                        m_stale_p,
                        artifacts_dir=art_dir,
                        expected_revision=None,
                        gate_mode="release-gate",
                    )
                    self.assertTrue(
                        any("source_tree_sha" in e and "!= Git HEAD" in e for e in errs_stale),
                        errs_stale,
                    )

                # --- 7. [P2] Symlink inside evidence/ rejected (both escaping to ../other/ and intra-evidence symlink) ---
                if os.name != "nt":
                    with self.subTest("p2_evidence_symlink_rejected"):
                        (repo / "other").mkdir(exist_ok=True)
                        ext_ev = repo / "other" / "ext.evidence.json"
                        ext_ev.write_text(json.dumps(make_ev_record(rev_c2, "evidence/art.bin", art_sha, tested_sha=rev_c2)), encoding="utf-8")
                        link_escape = repo / "evidence" / "link_escape.evidence.json"
                        link_escape.symlink_to("../other/ext.evidence.json")
                        link_local = repo / "evidence" / "link_local.evidence.json"
                        link_local.symlink_to("M16.CORE.evidence.json")
                        for sym_rel in ("evidence/link_escape.evidence.json", "evidence/link_local.evidence.json"):
                            errs_s1 = check_arch_docs._verify_signed_evidence_record(
                                req_id="M16.CORE",
                                req_rank=1,
                                target_release="1.2.0",
                                target_rank=1,
                                evidence_rel=sym_rel,
                                repo_root=repo,
                                anchors=anchors_loaded,
                                expected_revision=rev_c2,
                                has_git=True,
                                git_cache={},
                            )
                            self.assertTrue(any("symlink" in e or "does not resolve" in e for e in errs_s1), errs_s1)
                            errs_s2 = check_arch_docs._verify_candidate_evidence_ref(
                                label="candidate",
                                evidence_rel=sym_rel,
                                repo_root=repo,
                                artifacts_dir=art_dir,
                                anchors=anchors_loaded,
                                expected_release_version="1.2.0",
                                expected_source_tree_sha=rev_c2,
                                expected_target_triple=target_triple,
                            )
                            self.assertTrue(any("symlink" in e or "escapes" in e for e in errs_s2), errs_s2)

                # --- 5. [P2] SemVer: " v1.2.0" rejected, 1.2.1 vs 1.2.1-rc.1 rejected, 1.2.0 vs 1.2.0-rc.1 allowed ---
                with self.subTest("p2_semver_leading_space_and_prerelease_strict_lt"):
                    for name, rec_rel, tgt_ver, expect_pass in (
                        ("space_v", " v1.2.0", "1.2.1", False),
                        ("same_tuple_pre", "1.2.1", "1.2.1-rc.1", False),
                        ("gov_line_rc", "1.2.0", "1.2.0-rc.1", True),
                        ("strict_lt_pre", "1.2.0", "1.2.1-rc.1", True),
                    ):
                        ev_p = repo / "evidence" / f"sv_{name}.evidence.json"
                        ev_p.write_text(
                            json.dumps(make_ev_record(rev_c2, "evidence/art.bin", art_sha, tested_sha=rev_c2, target_release=rec_rel)),
                            encoding="utf-8",
                        )
                        errs_sv = check_arch_docs._verify_candidate_evidence_ref(
                            label="reused",
                            evidence_rel=f"evidence/sv_{name}.evidence.json",
                            repo_root=repo,
                            artifacts_dir=art_dir,
                            anchors=anchors_loaded,
                            expected_release_version=tgt_ver,
                            expected_source_tree_sha=rev_c2,
                            expected_target_triple=target_triple,
                            allow_earlier_release_line=True,
                        )
                        if expect_pass:
                            self.assertEqual(errs_sv, [], f"{name}: expected pass, got {errs_sv}")
                        else:
                            self.assertTrue(
                                any("target_release" in e for e in errs_sv),
                                f"{name}: expected target_release rejection, got {errs_sv}",
                            )

                # --- 8. [P2] suite_report_path r_failed != 0 (even unlisted), unlisted suite set mismatch, duplicate required_suites ---
                with self.subTest("p2_suite_report_failed_unlisted_and_duplicate_required"):
                    rep_fail_unlisted = {
                        "schema_version": 1,
                        "suites": [
                            {"name": "unit", "passed": 10, "failed": 0, "skipped": 0},
                            {"name": "hidden-integration", "passed": 5, "failed": 2, "skipped": 0},
                        ],
                    }
                    rf_bytes = json.dumps(rep_fail_unlisted).encode("utf-8")
                    (art_dir / "rep_fail.json").write_bytes(rf_bytes)
                    rf_sha = hashlib.sha256(rf_bytes).hexdigest()
                    m_rf = make_manifest("1.2.0-rc.1", rev_c2, art_sha, rf_sha)
                    m_rf["artifacts"][1] = {"name": "rep_fail.json", "kind": "report", "target": target_triple, "sha256": rf_sha, "path": "rep_fail.json"}
                    m_rf["suite_report_path"] = "rep_fail.json"
                    m_rf_p = art_dir / "m_rf.json"
                    m_rf_p.write_text(json.dumps(m_rf), encoding="utf-8")
                    errs_rf = check_arch_docs.check_candidate_manifest(
                        repo, m_rf_p, artifacts_dir=art_dir, expected_revision=rev_c2, gate_mode="rc-gate"
                    )
                    self.assertTrue(any("hidden-integration" in e and "failed=2 != 0" in e for e in errs_rf), errs_rf)
                    self.assertTrue(any("unlisted suite(s)" in e and "hidden-integration" in e for e in errs_rf), errs_rf)

                    # Duplicate suite name in required_suites
                    dup_suite = {
                        "suite": "unit",
                        "executable": "cargo test",
                        "runner": "ci",
                        "passed": 10,
                        "failed": 0,
                        "skipped": 0,
                        "skip_reasons": [],
                    }
                    m_dup = make_manifest("1.2.0-rc.1", rev_c2, art_sha, rep_sha, required_suites=[dup_suite, dup_suite])
                    m_dup_p = art_dir / "m_dup.json"
                    m_dup_p.write_text(json.dumps(m_dup), encoding="utf-8")
                    errs_dup = check_arch_docs.check_candidate_manifest(
                        repo, m_dup_p, artifacts_dir=art_dir, expected_revision=rev_c2, gate_mode="rc-gate"
                    )
                    self.assertTrue(any("duplicate required suite `unit`" in e for e in errs_dup), errs_dup)

                # --- 9. [P3] Unconditional suite_report_path required even in design mode ---
                with self.subTest("p3_suite_report_path_required_in_design_mode"):
                    m_nosrp = make_manifest("1.1.0", rev_c2, art_sha, rep_sha, include_srp=False)
                    m_nosrp_p = art_dir / "m_nosrp.json"
                    m_nosrp_p.write_text(json.dumps(m_nosrp), encoding="utf-8")
                    errs_nosrp = check_arch_docs.check_candidate_manifest(
                        repo, m_nosrp_p, artifacts_dir=art_dir, expected_revision=rev_c2, gate_mode="design"
                    )
                    self.assertTrue(any("missing required `suite_report_path`" in e for e in errs_nosrp), errs_nosrp)

            # --- 6. [P2] _load_trust_anchors rejects future created_at_epoch / revoked_at_epoch > registry_epoch ---
            with self.subTest("p2_trust_anchors_future_epochs_rejected"):
                ta_fut = td_path / "ta_future.json"
                ta_fut.write_text(
                    json.dumps(
                        make_anchors(
                            registry_epoch=5,
                            signers=[
                                {
                                    "key_id": "s-future-create",
                                    "algorithm": "hybrid-ed25519-ml-dsa-87",
                                    "status": "active",
                                    "created_at_epoch": 6,
                                    "expires_at_epoch": 100,
                                    "ed25519_public_key_hex": ed_pk,
                                    "ml_dsa_87_public_key_hex": ml_pk,
                                    "key_fingerprint_sha256": fp,
                                }
                            ],
                        )
                    ),
                    encoding="utf-8",
                )
                _, errs_fc = check_arch_docs._load_trust_anchors(ta_fut)
                self.assertTrue(any("future `created_at_epoch`" in e for e in errs_fc), errs_fc)

                ta_fut.write_text(
                    json.dumps(
                        make_anchors(
                            registry_epoch=5,
                            signers=[
                                {
                                    "key_id": "s-future-revoke",
                                    "algorithm": "hybrid-ed25519-ml-dsa-87",
                                    "status": "revoked",
                                    "created_at_epoch": 1,
                                    "expires_at_epoch": 100,
                                    "revoked_at_epoch": 6,
                                    "ed25519_public_key_hex": ed_pk,
                                    "ml_dsa_87_public_key_hex": ml_pk,
                                    "key_fingerprint_sha256": fp,
                                }
                            ],
                        )
                    ),
                    encoding="utf-8",
                )
                _, errs_fr = check_arch_docs._load_trust_anchors(ta_fut)
                self.assertTrue(any("future `revoked_at_epoch`" in e for e in errs_fr), errs_fr)

            # --- 3. [P1] rc-gate checks trust_anchors.json and TOML evidence (like design) ---
            # --- 4. [P2] --mode rc-gate --target-release 1.2.0 with 1.2.0-rc.1 & --mode release-gate --target-release 1.2.0 with 1.2.1 ---
            full_repo = td_path / "full_repo"
            _copy_minimal_repo_fixture(full_repo)
            with self.subTest("p1_rc_gate_rejects_broken_trust_anchors"):
                ta_orig = (full_repo / "evidence" / "trust_anchors.json").read_text(encoding="utf-8")
                try:
                    (full_repo / "evidence" / "trust_anchors.json").write_text("{broken json", encoding="utf-8")
                    errs_rc_ta = check_arch_docs.check_repo_consistency(full_repo, mode="rc-gate")
                    self.assertTrue(any("trust anchors" in e.lower() for e in errs_rc_ta), errs_rc_ta)
                finally:
                    (full_repo / "evidence" / "trust_anchors.json").write_text(ta_orig, encoding="utf-8")

            with self.subTest("p2_target_release_governing_line_for_rc_and_patch_ga"):
                with mock.patch.object(
                    check_arch_docs, "_verify_hybrid_pqc_signature_detailed", return_value=(True, None)
                ):
                    # Sync copied fixture evidence to rev_c2 so fail-closed rc-gate revision check passes
                    for ev_p in (full_repo / "evidence").glob("*.evidence.json"):
                        ev_d = json.loads(ev_p.read_text(encoding="utf-8"))
                        ev_d["source_tree_sha"] = rev_c2
                        if "tested_source_tree_sha" in ev_d:
                            ev_d["tested_source_tree_sha"] = rev_c2
                        ev_p.write_text(json.dumps(ev_d), encoding="utf-8")
                    m_rc = make_manifest("1.2.0-rc.1", rev_c2, art_sha, rep_sha, evidence_refs=[])
                    m_rc_p = art_dir / "m_rc_target.json"
                    m_rc_p.write_text(json.dumps(m_rc), encoding="utf-8")
                    errs_rc_tgt = check_arch_docs.check_repo_consistency(
                        full_repo,
                        mode="rc-gate",
                        target_release="1.2.0",
                        candidate_manifest_path=m_rc_p,
                        artifacts_dir=art_dir,
                        expected_revision=rev_c2,
                    )
                    self.assertEqual(errs_rc_tgt, [], errs_rc_tgt)

                    # release-gate with target_release=1.2.0 accepts 1.2.1 manifest (governing line 1.2.0)
                    ev_121 = make_ev_record(rev_c2, "uccd", art_sha, tested_sha=rev_c2, target_release="1.2.1")
                    oob_121 = td_path / "oob_121"
                    oob_121.mkdir()
                    (oob_121 / "M16.CORE.evidence.json").write_text(json.dumps(ev_121), encoding="utf-8")
                    ta_121 = td_path / "ta_121.json"
                    ta_121.write_text(json.dumps(make_anchors()), encoding="utf-8")
                    m_121 = make_manifest("1.2.1", rev_c2, art_sha, rep_sha, evidence_refs=["evidence/M16.CORE.evidence.json"])
                    m_121_p = art_dir / "m_121.json"
                    m_121_p.write_text(json.dumps(m_121), encoding="utf-8")
                    errs_121 = check_arch_docs.check_candidate_manifest(
                        full_repo,
                        m_121_p,
                        artifacts_dir=art_dir,
                        target_release="1.2.0",
                        expected_revision=rev_c2,
                        trust_anchors_path=ta_121,
                        gate_mode="release-gate",
                        evidence_dir=oob_121,
                    )
                    self.assertEqual(errs_121, [], errs_121)

                    # Wrong governing release line (2.0.0 vs target_release=1.2.0) MUST fail
                    m_200 = make_manifest("2.0.0", rev_c2, art_sha, rep_sha, evidence_refs=["evidence/M16.CORE.evidence.json"])
                    m_200_p = art_dir / "m_200.json"
                    m_200_p.write_text(json.dumps(m_200), encoding="utf-8")
                    errs_200 = check_arch_docs.check_candidate_manifest(
                        full_repo,
                        m_200_p,
                        artifacts_dir=art_dir,
                        target_release="1.2.0",
                        expected_revision=rev_c2,
                        trust_anchors_path=ta_121,
                        gate_mode="release-gate",
                        evidence_dir=oob_121,
                    )
                    self.assertTrue(any("governing release line" in e for e in errs_200), errs_200)

            with self.subTest("cli_rejects_evidence_dir_in_design_mode"):
                with contextlib.redirect_stderr(io.StringIO()):
                    with self.assertRaises(SystemExit) as cm:
                        check_arch_docs.main(["--mode", "design", "--evidence-dir", str(td_path)])
                self.assertEqual(cm.exception.code, 2)

    def test_round19_git_diff_evidence_dir_and_gate_hardening(self) -> None:
        """Regression tests for Round 19 (R6 + R10) findings 1-6."""
        clean_env = check_arch_docs._clean_git_env()
        ed_pk = "a1" * 32
        ml_pk = "b2" * 2592
        fp = check_arch_docs.compute_hybrid_key_fingerprint(ed_pk, ml_pk)
        ed_sig = "11" * 64
        ml_sig = "22" * 4627

        def make_anchors(signers: list[dict] | None = None) -> dict:
            if signers is None:
                signers = [
                    {
                        "key_id": "r19-signer",
                        "algorithm": "hybrid-ed25519-ml-dsa-87",
                        "status": "active",
                        "created_at_epoch": 1,
                        "expires_at_epoch": 9999999999,
                        "ed25519_public_key_hex": ed_pk,
                        "ml_dsa_87_public_key_hex": ml_pk,
                        "key_fingerprint_sha256": fp,
                        "allowed_workflows": [".github/workflows/release.yml"],
                    }
                ]
            return {
                "schema_version": 3,
                "registry_epoch": 10,
                "trust_floor_epoch": 1,
                "signers": signers,
            }

        def make_ev(rev: str, art_path: str, art_sha: str, target_release: str = "1.2.0") -> dict:
            return {
                "schema_version": 3,
                "requirement_id": "M16.CORE",
                "target_release": target_release,
                "workflow": ".github/workflows/release.yml",
                "status": "passed",
                "release_revision": rev,
                "tested_source_tree_sha": rev,
                "artifact_path": art_path,
                "artifact_sha256": art_sha,
                "signer_key_id": "r19-signer",
                "signature_algorithm": "hybrid-ed25519-ml-dsa-87",
                "ed25519_signature_hex": ed_sig,
                "ml_dsa_87_signature_hex": ml_sig,
            }

        def make_manifest(
            rv: str,
            sha: str,
            art_sha: str,
            rep_sha: str,
            evidence_refs: list[str],
        ) -> dict:
            return {
                "schema_version": 1,
                "release_version": rv,
                "source_tree_sha": sha,
                "target_triple": "x86_64-unknown-linux-gnu",
                "features": ["default"],
                "toolchain": {"rust": "rustc 1.99.1", "cmake_build_type": "RelWithDebInfo"},
                "artifacts": [
                    {
                        "name": "uccd",
                        "kind": "binary",
                        "target": "x86_64-unknown-linux-gnu",
                        "sha256": art_sha,
                        "path": "uccd",
                    },
                    {
                        "name": "suite-report.json",
                        "kind": "report",
                        "target": "x86_64-unknown-linux-gnu",
                        "sha256": rep_sha,
                        "path": "suite-report.json",
                    },
                ],
                "required_suites": [
                    {
                        "suite": "workspace-tests",
                        "executable": "cargo test",
                        "runner": "ubuntu-24.04",
                        "passed": 10,
                        "failed": 0,
                        "skipped": 0,
                        "skip_reasons": [],
                    }
                ],
                "suite_report_path": "suite-report.json",
                "evidence_refs": evidence_refs,
            }

        with tempfile.TemporaryDirectory() as td:
            td_path = Path(td)

            # --- 1. [P1] _verify_git_evidence_only_ancestor catches submodule gitlink changes even with ignore=all & diff.relative=true ---
            with self.subTest("p1_git_diff_catches_submodule_gitlink_change_under_ignore_all"):
                sub_src = td_path / "sub_src"
                sub_src.mkdir()
                subprocess.run(["git", "init", "-q", str(sub_src)], env=clean_env, check=True)
                subprocess.run(["git", "-C", str(sub_src), "config", "user.email", "t@example.com"], env=clean_env, check=True)
                subprocess.run(["git", "-C", str(sub_src), "config", "user.name", "T"], env=clean_env, check=True)
                (sub_src / "lib.rs").write_text("pub fn v() -> u32 { 1 }\n", encoding="utf-8")
                subprocess.run(["git", "-C", str(sub_src), "add", "."], env=clean_env, check=True)
                subprocess.run(["git", "-C", str(sub_src), "commit", "-q", "-m", "sub c1"], env=clean_env, check=True)

                parent = td_path / "parent_repo"
                parent.mkdir()
                subprocess.run(["git", "init", "-q", str(parent)], env=clean_env, check=True)
                subprocess.run(["git", "-C", str(parent), "config", "user.email", "t@example.com"], env=clean_env, check=True)
                subprocess.run(["git", "-C", str(parent), "config", "user.name", "T"], env=clean_env, check=True)
                subprocess.run(
                    ["git", "-C", str(parent), "-c", "protocol.file.allow=always", "submodule", "add", str(sub_src), "deps/sub"],
                    env=clean_env,
                    check=True,
                    capture_output=True,
                )
                (parent / "evidence").mkdir(exist_ok=True)
                (parent / "evidence" / "note.txt").write_text("v1\n", encoding="utf-8")
                subprocess.run(["git", "-C", str(parent), "add", "."], env=clean_env, check=True)
                subprocess.run(["git", "-C", str(parent), "commit", "-q", "-m", "c1 with submodule"], env=clean_env, check=True)
                c1 = check_arch_docs._get_git_head_revision(parent)
                self.assertIsNotNone(c1)

                # Configure submodule ignore=all and diff.relative=true inside repo config
                subprocess.run(["git", "-C", str(parent), "config", "submodule.deps/sub.ignore", "all"], env=clean_env, check=True)
                subprocess.run(["git", "-C", str(parent), "config", "diff.relative", "true"], env=clean_env, check=True)

                # Evidence-only commit still passes even with diff.relative=true
                (parent / "evidence" / "note.txt").write_text("v2\n", encoding="utf-8")
                subprocess.run(["git", "-C", str(parent), "add", "evidence/note.txt"], env=clean_env, check=True)
                subprocess.run(["git", "-C", str(parent), "commit", "-q", "-m", "c1b evidence only"], env=clean_env, check=True)
                c1b = check_arch_docs._get_git_head_revision(parent)
                self.assertIsNotNone(c1b)
                self.assertTrue(
                    check_arch_docs._verify_git_evidence_only_ancestor(parent, c1, c1b)
                )

                # Advance submodule commit and update gitlink in parent (no other file changed)
                (sub_src / "lib.rs").write_text("pub fn v() -> u32 { 2 }\n", encoding="utf-8")
                subprocess.run(["git", "-C", str(sub_src), "add", "lib.rs"], env=clean_env, check=True)
                subprocess.run(["git", "-C", str(sub_src), "commit", "-q", "-m", "sub c2"], env=clean_env, check=True)
                subprocess.run(
                    ["git", "-C", str(parent / "deps" / "sub"), "pull", "-q", "origin", "HEAD"],
                    env=clean_env,
                    check=True,
                )
                subprocess.run(["git", "-C", str(parent), "add", "deps/sub"], env=clean_env, check=True)
                subprocess.run(["git", "-C", str(parent), "commit", "-q", "-m", "c2 submodule gitlink bump"], env=clean_env, check=True)
                c2 = check_arch_docs._get_git_head_revision(parent)
                self.assertIsNotNone(c2)
                self.assertFalse(
                    check_arch_docs._verify_git_evidence_only_ancestor(parent, c1, c2),
                    "Submodule gitlink change must NOT be hidden by submodule.<name>.ignore=all",
                )

            # --- 2. [P3] _verify_git_evidence_only_ancestor fails closed cleanly on non-UTF-8 paths ---
            with self.subTest("p3_git_diff_non_utf8_path_fails_closed_without_crash"):
                fake_anc = subprocess.CompletedProcess(["git"], 0, stdout="", stderr="")
                fake_diff = subprocess.CompletedProcess(["git"], 0, stdout=b"src/\xffbad.rs\x00", stderr=b"")
                with mock.patch.object(check_arch_docs.subprocess, "run", side_effect=[fake_anc, fake_diff]):
                    ok_bytes = check_arch_docs._verify_git_evidence_only_ancestor(
                        td_path, "1" * 40, "2" * 40
                    )
                self.assertFalse(ok_bytes)

                with mock.patch.object(
                    check_arch_docs.subprocess,
                    "run",
                    side_effect=UnicodeDecodeError("utf-8", b"\xff", 0, 1, "invalid start byte"),
                ):
                    ok_exc = check_arch_docs._verify_git_evidence_only_ancestor(
                        td_path, "3" * 40, "4" * 40
                    )
                self.assertFalse(ok_exc)

            # --- 3. [P1] --evidence-dir artifact precedence over stale in-repo artifact + flat layout + candidate manifest ---
            rev = "a" * 40
            repo_art = td_path / "repo_art"
            (repo_art / "evidence" / "artifacts").mkdir(parents=True)
            # Stale in-repo artifact with OLD bytes
            (repo_art / "evidence" / "artifacts" / "run.log").write_bytes(b"STALE-IN-REPO-LOG\n")

            fresh_log_bytes = b"FRESH-OUT-OF-BAND-LOG\n"
            fresh_log_sha = hashlib.sha256(fresh_log_bytes).hexdigest()

            art_dir = td_path / "dist_r19"
            art_dir.mkdir()
            bin_bytes = b"UCC-BIN-R19\n"
            (art_dir / "uccd").write_bytes(bin_bytes)
            bin_sha = hashlib.sha256(bin_bytes).hexdigest()
            rep_bytes = (
                json.dumps(
                    {
                        "schema_version": 1,
                        "suites": [{"name": "workspace-tests", "passed": 10, "failed": 0, "skipped": 0}],
                    }
                )
                + "\n"
            ).encode("utf-8")
            (art_dir / "suite-report.json").write_bytes(rep_bytes)
            rep_sha = hashlib.sha256(rep_bytes).hexdigest()

            ta_r19 = td_path / "ta_r19.json"
            ta_r19.write_text(json.dumps(make_anchors()), encoding="utf-8")
            anchors_map, a_errs = check_arch_docs._load_trust_anchors(ta_r19)
            self.assertEqual(a_errs, [], a_errs)

            ev_obj = make_ev(rev, "evidence/artifacts/run.log", fresh_log_sha, target_release="1.2.0")
            m_r19 = make_manifest("1.2.0", rev, bin_sha, rep_sha, evidence_refs=["evidence/M16.CORE.evidence.json"])
            m_r19_path = art_dir / "manifest_r19.json"
            m_r19_path.write_text(json.dumps(m_r19), encoding="utf-8")

            with mock.patch.object(
                check_arch_docs, "_verify_hybrid_pqc_signature_detailed", return_value=(True, None)
            ):
                # 3a. Nested evidence_dir layout takes precedence over stale in-repo artifact
                with self.subTest("p1_evidence_dir_nested_artifact_precedence"):
                    oob_nested = td_path / "oob_nested"
                    (oob_nested / "evidence" / "artifacts").mkdir(parents=True)
                    (oob_nested / "evidence" / "M16.CORE.evidence.json").write_text(
                        json.dumps(ev_obj), encoding="utf-8"
                    )
                    (oob_nested / "evidence" / "artifacts" / "run.log").write_bytes(fresh_log_bytes)

                    errs_signed = check_arch_docs._verify_signed_evidence_record(
                        req_id="M16.CORE",
                        req_rank=check_arch_docs.RELEASE_ORDER["1.2.0"],
                        target_release="1.2.0",
                        target_rank=check_arch_docs.RELEASE_ORDER["1.2.0"],
                        evidence_rel="evidence/M16.CORE.evidence.json",
                        repo_root=repo_art,
                        anchors=anchors_map,
                        expected_revision=rev,
                        has_git=False,
                        git_cache={},
                        evidence_dir=oob_nested,
                    )
                    self.assertEqual(errs_signed, [], errs_signed)

                    errs_cand = check_arch_docs.check_candidate_manifest(
                        repo_art,
                        m_r19_path,
                        artifacts_dir=art_dir,
                        release_version="1.2.0",
                        expected_revision=rev,
                        trust_anchors_path=ta_r19,
                        gate_mode="release-gate",
                        evidence_dir=oob_nested,
                    )
                    self.assertEqual(errs_cand, [], errs_cand)

                # 3b. Flat evidence_dir layout (artifacts/run.log without leading evidence/)
                with self.subTest("p1_evidence_dir_flat_artifact_layout"):
                    oob_flat = td_path / "oob_flat"
                    (oob_flat / "artifacts").mkdir(parents=True)
                    (oob_flat / "M16.CORE.evidence.json").write_text(json.dumps(ev_obj), encoding="utf-8")
                    (oob_flat / "artifacts" / "run.log").write_bytes(fresh_log_bytes)

                    errs_signed_flat = check_arch_docs._verify_signed_evidence_record(
                        req_id="M16.CORE",
                        req_rank=check_arch_docs.RELEASE_ORDER["1.2.0"],
                        target_release="1.2.0",
                        target_rank=check_arch_docs.RELEASE_ORDER["1.2.0"],
                        evidence_rel="evidence/M16.CORE.evidence.json",
                        repo_root=repo_art,
                        anchors=anchors_map,
                        expected_revision=rev,
                        has_git=False,
                        git_cache={},
                        evidence_dir=oob_flat,
                    )
                    self.assertEqual(errs_signed_flat, [], errs_signed_flat)

                    errs_cand_flat = check_arch_docs.check_candidate_manifest(
                        repo_art,
                        m_r19_path,
                        artifacts_dir=art_dir,
                        release_version="1.2.0",
                        expected_revision=rev,
                        trust_anchors_path=ta_r19,
                        gate_mode="release-gate",
                        evidence_dir=oob_flat,
                    )
                    self.assertEqual(errs_cand_flat, [], errs_cand_flat)

                # 3c. Symlinked artifact inside evidence_dir is rejected (disallow_symlink=True)
                if os.name != "nt":
                    with self.subTest("p1_evidence_dir_symlink_artifact_rejected"):
                        oob_sym = td_path / "oob_sym"
                        (oob_sym / "artifacts").mkdir(parents=True)
                        outside_log = td_path / "outside_run.log"
                        outside_log.write_bytes(fresh_log_bytes)
                        (oob_sym / "M16.CORE.evidence.json").write_text(json.dumps(ev_obj), encoding="utf-8")
                        (oob_sym / "artifacts" / "run.log").symlink_to(outside_log)

                        # Symlink in evidence_dir must not be followed; fallback hits stale repo file -> SHA mismatch
                        errs_sym = check_arch_docs.check_candidate_manifest(
                            repo_art,
                            m_r19_path,
                            artifacts_dir=art_dir,
                            release_version="1.2.0",
                            expected_revision=rev,
                            trust_anchors_path=ta_r19,
                            gate_mode="release-gate",
                            evidence_dir=oob_sym,
                        )
                        self.assertTrue(
                            any("SHA-256 mismatch" in e or "does not exist" in e for e in errs_sym),
                            errs_sym,
                        )

                # --- 4. [P2] check_candidate_manifest fails closed without .git and without expected_revision ---
                with self.subTest("p2_candidate_manifest_non_git_without_expected_revision_fails_closed"):
                    self.assertFalse((repo_art / ".git").exists())
                    errs_no_git_ga = check_arch_docs.check_candidate_manifest(
                        repo_art,
                        m_r19_path,
                        artifacts_dir=art_dir,
                        release_version="1.2.0",
                        expected_revision=None,
                        trust_anchors_path=ta_r19,
                        gate_mode="release-gate",
                        evidence_dir=td_path / "oob_nested",
                    )
                    self.assertTrue(
                        any("without a Git repository or explicit `--expected-revision`" in e for e in errs_no_git_ga),
                        errs_no_git_ga,
                    )

                    m_rc = make_manifest("1.2.0-rc.1", rev, bin_sha, rep_sha, evidence_refs=[])
                    m_rc_path = art_dir / "manifest_rc_r19.json"
                    m_rc_path.write_text(json.dumps(m_rc), encoding="utf-8")
                    errs_no_git_rc = check_arch_docs.check_candidate_manifest(
                        repo_art,
                        m_rc_path,
                        artifacts_dir=art_dir,
                        release_version="1.2.0-rc.1",
                        expected_revision=None,
                        gate_mode="rc-gate",
                    )
                    self.assertTrue(
                        any("without a Git repository or explicit `--expected-revision`" in e for e in errs_no_git_rc),
                        errs_no_git_rc,
                    )

                # --- 5. [P2] --mode release-gate rejects prerelease manifest (even with empty evidence_refs) ---
                with self.subTest("p2_release_gate_rejects_prerelease_manifest"):
                    m_rc = make_manifest("1.2.0-rc.1", rev, bin_sha, rep_sha, evidence_refs=[])
                    m_rc_path = art_dir / "manifest_rc_reject.json"
                    m_rc_path.write_text(json.dumps(m_rc), encoding="utf-8")

                    errs_pre_ga = check_arch_docs.check_candidate_manifest(
                        repo_art,
                        m_rc_path,
                        artifacts_dir=art_dir,
                        expected_revision=rev,
                        gate_mode="release-gate",
                    )
                    self.assertTrue(
                        any("prerelease" in e and "release-gate" in e and "rc-gate" in e for e in errs_pre_ga),
                        errs_pre_ga,
                    )

                    # CLI --mode release-gate with prerelease manifest must also exit non-zero
                    out_buf, err_buf = io.StringIO(), io.StringIO()
                    with contextlib.redirect_stdout(out_buf), contextlib.redirect_stderr(err_buf):
                        rc_pre = check_arch_docs.main(
                            [
                                "--repo-root", str(repo_art),
                                "--mode", "release-gate",
                                "--candidate-manifest", str(m_rc_path),
                                "--artifacts-dir", str(art_dir),
                                "--expected-revision", rev,
                            ]
                        )
                    self.assertNotEqual(rc_pre, 0)
                    self.assertIn("prerelease", err_buf.getvalue())

                    # Same prerelease manifest passes under rc-gate
                    errs_pre_rc = check_arch_docs.check_candidate_manifest(
                        repo_art,
                        m_rc_path,
                        artifacts_dir=art_dir,
                        expected_revision=rev,
                        gate_mode="rc-gate",
                    )
                    self.assertEqual(errs_pre_rc, [], errs_pre_rc)

                    # Round 20 [P2]: non-prerelease < 1.2.0 (e.g. 1.1.0) with empty evidence_refs
                    # MUST ALSO be rejected under explicit --mode release-gate.
                    m_pre12 = dict(m_rc)
                    m_pre12["release_version"] = "1.1.0"
                    m_pre12_path = td_path / "m_pre12.json"
                    m_pre12_path.write_text(json.dumps(m_pre12), encoding="utf-8")
                    errs_pre12_ga = check_arch_docs.check_candidate_manifest(
                        repo_art,
                        m_pre12_path,
                        artifacts_dir=art_dir,
                        expected_revision=rev,
                        gate_mode="release-gate",
                    )
                    self.assertTrue(
                        any("routes to `design`" in e and "--mode release-gate" in e for e in errs_pre12_ga),
                        errs_pre12_ga,
                    )

            # --- 6. [P2] check_repo_consistency honors trust_anchors_path in rc-gate ---
            with self.subTest("p2_rc_gate_honors_trust_anchors_path"):
                full_repo = td_path / "full_repo_ta"
                _copy_minimal_repo_fixture(full_repo)
                orig_ta_text = (full_repo / "evidence" / "trust_anchors.json").read_text(encoding="utf-8")
                ext_valid_ta = td_path / "ext_valid_ta.json"
                ext_valid_ta.write_text(orig_ta_text, encoding="utf-8")

                sample_ev = json.loads((full_repo / "evidence" / "M16.CORE.evidence.json").read_text(encoding="utf-8"))
                fixture_sha = sample_ev.get("tested_source_tree_sha") or sample_ev["source_tree_sha"]

                # Break in-repo trust_anchors.json; passing valid external trust_anchors_path MUST succeed
                # when signature verification and revision match under fail-closed rc-gate.
                (full_repo / "evidence" / "trust_anchors.json").write_text("{corrupt json", encoding="utf-8")
                with mock.patch.object(
                    check_arch_docs, "_verify_hybrid_pqc_signature_detailed", return_value=(True, None)
                ):
                    errs_with_ext = check_arch_docs.check_repo_consistency(
                        full_repo,
                        mode="rc-gate",
                        trust_anchors_path=ext_valid_ta,
                        expected_revision=fixture_sha,
                    )
                self.assertEqual(errs_with_ext, [], errs_with_ext)

                # Restore valid in-repo trust_anchors.json; passing broken external trust_anchors_path MUST fail
                (full_repo / "evidence" / "trust_anchors.json").write_text(orig_ta_text, encoding="utf-8")
                ext_bad_ta = td_path / "ext_bad_ta.json"
                ext_bad_ta.write_text("{corrupt external", encoding="utf-8")
                errs_with_bad_ext = check_arch_docs.check_repo_consistency(
                    full_repo,
                    mode="rc-gate",
                    trust_anchors_path=ext_bad_ta,
                    expected_revision=fixture_sha,
                )
                self.assertTrue(
                    any("trust anchors" in e.lower() or "json" in e.lower() for e in errs_with_bad_ext),
                    errs_with_bad_ext,
                )

                # In fail-closed rc-gate, signature verification MUST run even without an explicit verifier flag.
                bad_verifier = td_path / "missing_ucc_e6_verify"
                errs_with_bad_verifier = check_arch_docs.check_repo_consistency(
                    full_repo,
                    mode="rc-gate",
                    trust_anchors_path=ext_valid_ta,
                    expected_revision=fixture_sha,
                    pqc_verifier_bin=bad_verifier,
                )
                self.assertTrue(
                    any(
                        "pqc verifier" in e.lower() and "rc-gate evidence check" in e.lower()
                        for e in errs_with_bad_verifier
                    ),
                    errs_with_bad_verifier,
                )


    def test_ucc16_independent_suite_policy_and_skip_reasons(self) -> None:
        """UCC-16: Candidate manifest must satisfy independent mandatory suite policy & skip allowlist."""
        with tempfile.TemporaryDirectory(prefix="ucc16_suite_pol_") as td:
            root = Path(td) / "repo"
            art_dir = Path(td) / "dist"
            root.mkdir(parents=True)
            art_dir.mkdir(parents=True)
            rev = "a" * 40
            pkg_file = art_dir / "ucc-1.2.0-rc.1.tar.gz"
            pkg_file.write_bytes(b"tarball-bytes")
            pkg_sha = hashlib.sha256(pkg_file.read_bytes()).hexdigest()

            def _write_manifest(suites: list[dict], *, report_sha: str | None = rev) -> Path:
                rep: dict = {
                    "schema_version": 1,
                    "suites": [
                        {
                            "name": s["suite"],
                            "passed": s["passed"],
                            "failed": s["failed"],
                            "skipped": s["skipped"],
                        }
                        for s in suites
                    ],
                }
                if report_sha is not None:
                    rep["source_tree_sha"] = report_sha
                rep_file = art_dir / "verify-suite-counts.json"
                rep_file.write_text(json.dumps(rep), encoding="utf-8")
                rep_sha_val = hashlib.sha256(rep_file.read_bytes()).hexdigest()
                m = {
                    "schema_version": 1,
                    "release_version": "1.2.0-rc.1",
                    "source_tree_sha": rev,
                    "target_triple": "x86_64-unknown-linux-gnu",
                    "features": ["default"],
                    "toolchain": {"rust": "rustc 1.99.1", "cmake_build_type": "Release"},
                    "artifacts": [
                        {
                            "name": pkg_file.name,
                            "kind": "tarball",
                            "target": "x86_64-unknown-linux-gnu",
                            "sha256": pkg_sha,
                            "path": pkg_file.name,
                        },
                        {
                            "name": rep_file.name,
                            "kind": "report",
                            "target": "x86_64-unknown-linux-gnu",
                            "sha256": rep_sha_val,
                            "path": rep_file.name,
                        },
                    ],
                    "required_suites": suites,
                    "suite_report_path": rep_file.name,
                    "evidence_refs": [],
                }
                mp = art_dir / "candidate-manifest.json"
                mp.write_text(json.dumps(m), encoding="utf-8")
                return mp

            full_suites = [
                {
                    "suite": "workspace-release-tests",
                    "executable": "cargo test --workspace --release --locked",
                    "runner": "ubuntu-24.04",
                    "passed": 2000,
                    "failed": 0,
                    "skipped": 2,
                    "skip_reasons": [
                        "ignored: ha08_reproducible_core_benchmarks",
                        "ignored: ha_plus_06_long_running_soak_rss_and_thread_stability",
                    ],
                },
                {
                    "suite": "sim-mode-a-tests",
                    "executable": "cargo test --manifest-path tools/Cargo.toml",
                    "runner": "ubuntu-24.04",
                    "passed": 359,
                    "failed": 0,
                    "skipped": 0,
                    "skip_reasons": [],
                },
                {
                    "suite": "uwcc-kernel-no-std-tests",
                    "executable": "rustc --test",
                    "runner": "ubuntu-24.04",
                    "passed": 22,
                    "failed": 0,
                    "skipped": 0,
                    "skip_reasons": [],
                },
                {
                    "suite": "offline-tarball-smoke",
                    "executable": "cargo check --workspace --offline --locked",
                    "runner": "ubuntu-24.04",
                    "passed": 12,
                    "failed": 0,
                    "skipped": 0,
                    "skip_reasons": [],
                },
            ]
            # 1. Full compliant manifest passes
            mp_ok = _write_manifest(full_suites)
            errs_ok = check_arch_docs.check_candidate_manifest(
                root,
                mp_ok,
                artifacts_dir=art_dir,
                release_version="1.2.0-rc.1",
                expected_revision=rev,
                gate_mode="rc-gate",
                enforce_suite_policy=True,
            )
            self.assertEqual(errs_ok, [], errs_ok)

            # 2. Two mutually consistent incomplete lists (missing sim-mode-a-tests) MUST fail
            mp_incomplete = _write_manifest([s for s in full_suites if s["suite"] != "sim-mode-a-tests"])
            errs_inc = check_arch_docs.check_candidate_manifest(
                root,
                mp_incomplete,
                artifacts_dir=art_dir,
                release_version="1.2.0-rc.1",
                expected_revision=rev,
                gate_mode="rc-gate",
                enforce_suite_policy=True,
            )
            self.assertTrue(
                any("missing mandatory policy suite" in e and "sim-mode-a-tests" in e for e in errs_inc),
                errs_inc,
            )

            # 3. Unapproved ad-hoc skip reason MUST fail
            bad_skip = [dict(s) for s in full_suites]
            bad_skip[0] = dict(bad_skip[0], skipped=1, skip_reasons=["skipped because flaky on CI"])
            mp_bad_skip = _write_manifest(bad_skip)
            errs_skip = check_arch_docs.check_candidate_manifest(
                root,
                mp_bad_skip,
                artifacts_dir=art_dir,
                release_version="1.2.0-rc.1",
                expected_revision=rev,
                gate_mode="rc-gate",
                enforce_suite_policy=True,
            )
            self.assertTrue(any("not permitted by suite policy" in e for e in errs_skip), errs_skip)

            # 4. Missing source_tree_sha in suite_report MUST fail under enforce_suite_policy
            mp_no_sha = _write_manifest(full_suites, report_sha=None)
            errs_no_sha = check_arch_docs.check_candidate_manifest(
                root,
                mp_no_sha,
                artifacts_dir=art_dir,
                release_version="1.2.0-rc.1",
                expected_revision=rev,
                gate_mode="rc-gate",
                enforce_suite_policy=True,
            )
            self.assertTrue(any("missing required `source_tree_sha`" in e for e in errs_no_sha), errs_no_sha)

    def test_ucc20_external_monotone_trust_floor_enforcement(self) -> None:
        """UCC-20: External monotone trust floor rejects checkout rollback and expired keys."""
        clean_env = {
            k: v for k, v in os.environ.items()
            if k not in ("UCC_MIN_TRUST_FLOOR_EPOCH", "UCC_TRUST_FLOOR_FILE")
        }
        with mock.patch.dict(os.environ, clean_env, clear=True), tempfile.TemporaryDirectory(prefix="ucc20_floor_") as td:
            td_path = Path(td)
            ta_path = td_path / "trust_anchors.json"
            ed_pub = "11" * 32
            ml_pub = "22" * 2592
            fp = check_arch_docs.compute_hybrid_key_fingerprint(ed_pub, ml_pub)
            ta_obj = {
                "schema_version": 3,
                "registry_epoch": 5,
                "trust_floor_epoch": 5,
                "signers": [
                    {
                        "key_id": "signer-v1",
                        "algorithm": "hybrid-ed25519-ml-dsa-87",
                        "ed25519_public_key_hex": ed_pub,
                        "ml_dsa_87_public_key_hex": ml_pub,
                        "key_fingerprint_sha256": fp,
                        "status": "active",
                        "created_at_epoch": 1,
                        "expires_at_epoch": 10,
                    }
                ],
            }
            ta_path.write_text(json.dumps(ta_obj), encoding="utf-8")

            # 1. Up-to-date bundle with external floor <= registry_epoch passes
            anchors, errs_ok = check_arch_docs._load_trust_anchors(ta_path, min_trust_floor_epoch=5)
            self.assertEqual(errs_ok, [], errs_ok)
            self.assertIn("signer-v1", anchors)

            # 2. Old checkout rollback (registry_epoch=5 < external_floor=6) MUST fail closed
            _, errs_rb = check_arch_docs._load_trust_anchors(ta_path, min_trust_floor_epoch=6)
            self.assertTrue(
                any("external trust floor rollback rejected" in e for e in errs_rb),
                errs_rb,
            )

            # 3. Trust floor file (JSON and plain int) resolves monotonically
            json_floor = td_path / "floor.json"
            json_floor.write_text(json.dumps({"trust_floor_epoch": 7}), encoding="utf-8")
            val, f_errs = check_arch_docs._resolve_external_trust_floor(
                min_trust_floor_epoch=5, trust_floor_file=json_floor
            )
            self.assertEqual(f_errs, [], f_errs)
            self.assertEqual(val, 7)

            # 4. require_external_trust_floor=True without any floor MUST fail closed
            _, req_errs = check_arch_docs._resolve_external_trust_floor(
                require_external_trust_floor=True
            )
            self.assertTrue(any("external monotone trust floor is required" in e for e in req_errs), req_errs)

    def test_ucc19_promoted_payload_coverage_enforcement(self) -> None:
        """UCC-19: Promoted GA payloads uncovered by verified E6 evidence must be rejected."""
        with tempfile.TemporaryDirectory(prefix="ucc19_payload_") as td:
            root = Path(td) / "repo"
            art_dir = Path(td) / "dist"
            root.mkdir(parents=True)
            art_dir.mkdir(parents=True)
            rev = "b" * 40
            pkg_file = art_dir / "ucc-1.2.0.tar.gz"
            pkg_file.write_bytes(b"promoted-payload")
            pkg_sha = hashlib.sha256(pkg_file.read_bytes()).hexdigest()
            rep_file = art_dir / "verify-suite-counts.json"
            rep_file.write_text(
                json.dumps(
                    {
                        "schema_version": 1,
                        "source_tree_sha": rev,
                        "suites": [{"name": "workspace-release-tests", "passed": 10, "failed": 0, "skipped": 0}],
                    }
                ),
                encoding="utf-8",
            )
            rep_sha = hashlib.sha256(rep_file.read_bytes()).hexdigest()
            manifest = {
                "schema_version": 1,
                "release_version": "1.2.0",
                "source_tree_sha": rev,
                "target_triple": "x86_64-unknown-linux-gnu",
                "features": ["default"],
                "toolchain": {"rust": "rustc 1.99.1", "cmake_build_type": "Release"},
                "artifacts": [
                    {
                        "name": pkg_file.name,
                        "kind": "tarball",
                        "target": "x86_64-unknown-linux-gnu",
                        "sha256": pkg_sha,
                        "path": pkg_file.name,
                    },
                    {
                        "name": rep_file.name,
                        "kind": "report",
                        "target": "x86_64-unknown-linux-gnu",
                        "sha256": rep_sha,
                        "path": rep_file.name,
                    },
                ],
                "required_suites": [
                    {
                        "suite": "workspace-release-tests",
                        "executable": "cargo test",
                        "runner": "ubuntu-24.04",
                        "passed": 10,
                        "failed": 0,
                        "skipped": 0,
                        "skip_reasons": [],
                    }
                ],
                "suite_report_path": rep_file.name,
                "evidence_refs": [],
            }
            mp = art_dir / "candidate-manifest.json"
            mp.write_text(json.dumps(manifest), encoding="utf-8")
            errs = check_arch_docs.check_candidate_manifest(
                root,
                mp,
                artifacts_dir=art_dir,
                release_version="1.2.0",
                expected_revision=rev,
                gate_mode="release-gate",
                require_payload_coverage=True,
            )
            self.assertTrue(
                any("promoted payload `ucc-1.2.0.tar.gz`" in e and "not covered" in e for e in errs),
                errs,
            )

    def test_r5_01_canonical_payload_binds_subject_digests_against_tampering(self) -> None:
        """R5-01 / R10-001: Injecting tested_subject_sha256 or subject_digests must alter canonical payload."""
        base_rec = {
            "schema_version": 3,
            "signature_algorithm": "hybrid-ed25519-ml-dsa-87",
            "requirement_id": "STAND.DRIVER",
            "target_release": "1.2.0",
            "workflow": "formal-and-assurance.yml",
            "status": "verified",
            "release_revision": "a" * 40,
            "artifact_path": "evidence/artifacts/report.json",
            "artifact_sha256": "1" * 64,
            "signer_key_id": "signer-v1",
        }
        p_base = check_arch_docs.canonical_evidence_payload(base_rec)
        rec_ts = dict(base_rec, tested_subject_sha256="2" * 64)
        self.assertNotEqual(p_base, check_arch_docs.canonical_evidence_payload(rec_ts))

        rec_list = dict(base_rec, subject_digests=["2" * 64, "3" * 64])
        rec_list_reordered = dict(base_rec, subject_digests=["3" * 64, "2" * 64])
        self.assertNotEqual(p_base, check_arch_docs.canonical_evidence_payload(rec_list))
        self.assertEqual(
            check_arch_docs.canonical_evidence_payload(rec_list),
            check_arch_docs.canonical_evidence_payload(rec_list_reordered),
        )
        rec_dict = dict(base_rec, subject_digests={"tarball": "2" * 64})
        self.assertNotEqual(p_base, check_arch_docs.canonical_evidence_payload(rec_dict))
        self.assertNotEqual(
            check_arch_docs.canonical_evidence_payload(rec_list),
            check_arch_docs.canonical_evidence_payload(rec_dict),
        )

        # Also verify live STAND.DRIVER.evidence.json rejects tampering if ucc-e6-verify is available
        live_ev = REPO_ROOT / "evidence/STAND.DRIVER.evidence.json"
        live_ta = REPO_ROOT / "evidence/trust_anchors.json"
        if live_ev.is_file() and live_ta.is_file():
            raw = json.loads(live_ev.read_text(encoding="utf-8"))
            p_orig = check_arch_docs.canonical_evidence_payload(raw)
            tampered = dict(raw, subject_digests=["f" * 64])
            self.assertNotEqual(p_orig, check_arch_docs.canonical_evidence_payload(tampered))

    def test_r5_02_rc_gate_and_empty_evidence_enforce_external_trust_floor(self) -> None:
        """R5-02 / R5-F01 / R5-F03 / R5-F05: rc-gate, design env, empty evidence_refs, and monotone trust floor."""
        clean_env = {
            k: v for k, v in os.environ.items()
            if k not in ("UCC_MIN_TRUST_FLOOR_EPOCH", "UCC_TRUST_FLOOR_FILE")
        }
        with self._cached_live_leak_guard(), mock.patch.dict(os.environ, clean_env, clear=True):
            # 1. check_repo_consistency in rc-gate with require_external_trust_floor=True and no floor MUST fail
            errs_req = check_arch_docs.check_repo_consistency(
                REPO_ROOT, mode="rc-gate", require_external_trust_floor=True
            )
            self.assertTrue(
                any("external monotone trust floor is required" in e for e in errs_req),
                errs_req,
            )
            # 2. check_repo_consistency in rc-gate with floor > registry_epoch MUST fail rollback
            errs_rb = check_arch_docs.check_repo_consistency(
                REPO_ROOT,
                mode="rc-gate",
                min_trust_floor_epoch=999999,
                require_external_trust_floor=True,
            )
            self.assertTrue(
                any("external trust floor rollback rejected" in e for e in errs_rb),
                errs_rb,
            )
            # 3. R5-F03 / R10-002: check_repo_consistency in design mode honors UCC_MIN_TRUST_FLOOR_EPOCH & UCC_TRUST_FLOOR_FILE
            with mock.patch.dict(os.environ, {"UCC_MIN_TRUST_FLOOR_EPOCH": "999999"}):
                errs_design_rb = check_arch_docs.check_repo_consistency(REPO_ROOT, mode="design")
                self.assertTrue(
                    any("external trust floor rollback rejected" in e for e in errs_design_rb),
                    errs_design_rb,
                )
            with mock.patch.dict(os.environ, {"UCC_MIN_TRUST_FLOOR_EPOCH": "not-an-int"}):
                errs_design_bad = check_arch_docs.check_repo_consistency(REPO_ROOT, mode="design")
                self.assertTrue(
                    any("invalid `UCC_MIN_TRUST_FLOOR_EPOCH`" in e for e in errs_design_bad),
                    errs_design_bad,
                )
            # 4. _resolve_external_trust_floor edge cases: bool, 0, -1, plain-int file, monotone max across CLI+env files
            with tempfile.TemporaryDirectory(prefix="r5_02_floor_") as td:
                td_path = Path(td)
                plain_f = td_path / "floor.txt"
                plain_f.write_text("9\n", encoding="utf-8")
                val, f_errs = check_arch_docs._resolve_external_trust_floor(trust_floor_file=plain_f)
                self.assertEqual(f_errs, [], f_errs)
                self.assertEqual(val, 9)

                # R5-F01: CLI trust_floor_file must NOT shadow higher UCC_TRUST_FLOOR_FILE or hide broken env file
                env_floor = td_path / "env_floor.json"
                env_floor.write_text(json.dumps({"trust_floor_epoch": 15}), encoding="utf-8")
                cli_floor = td_path / "cli_floor.json"
                cli_floor.write_text(json.dumps({"trust_floor_epoch": 3}), encoding="utf-8")
                with mock.patch.dict(os.environ, {"UCC_TRUST_FLOOR_FILE": str(env_floor)}):
                    val_both, both_errs = check_arch_docs._resolve_external_trust_floor(
                        trust_floor_file=cli_floor
                    )
                    self.assertEqual(both_errs, [], both_errs)
                    self.assertEqual(val_both, 15)
                with mock.patch.dict(os.environ, {"UCC_TRUST_FLOOR_FILE": str(td_path / "missing.json")}):
                    _, broken_env_errs = check_arch_docs._resolve_external_trust_floor(
                        trust_floor_file=cli_floor
                    )
                    self.assertTrue(
                        any("external trust floor file not found" in e for e in broken_env_errs),
                        broken_env_errs,
                    )

                _, bool_errs = check_arch_docs._resolve_external_trust_floor(min_trust_floor_epoch=True)  # type: ignore[arg-type]
                self.assertTrue(bool_errs)
                _, zero_errs = check_arch_docs._resolve_external_trust_floor(min_trust_floor_epoch=0)
                self.assertTrue(zero_errs)
                _, neg_errs = check_arch_docs._resolve_external_trust_floor(min_trust_floor_epoch=-1)
                self.assertTrue(neg_errs)

                with mock.patch.dict(os.environ, {"UCC_MIN_TRUST_FLOOR_EPOCH": "12"}):
                    val_max, m_errs = check_arch_docs._resolve_external_trust_floor(min_trust_floor_epoch=5)
                    self.assertEqual(m_errs, [], m_errs)
                    self.assertEqual(val_max, 12)

                # 5. R5-F05: explicit check_candidate_manifest with evidence_refs=[] enforces external trust floor
                art_dir = td_path / "dist"
                art_dir.mkdir()
                rev = "d" * 40
                rep_file = art_dir / "verify-suite-counts.json"
                rep_file.write_text(
                    json.dumps(
                        {
                            "schema_version": 1,
                            "source_tree_sha": rev,
                            "suites": [{"name": "workspace-release-tests", "passed": 5, "failed": 0, "skipped": 0}],
                        }
                    ),
                    encoding="utf-8",
                )
                rep_sha = hashlib.sha256(rep_file.read_bytes()).hexdigest()
                mp = art_dir / "candidate-manifest.json"
                mp.write_text(
                    json.dumps(
                        {
                            "schema_version": 1,
                            "release_version": "1.2.0-rc1",
                            "source_tree_sha": rev,
                            "target_triple": "x86_64-unknown-linux-gnu",
                            "features": ["default"],
                            "toolchain": {"rust": "rustc 1.99.1", "cmake_build_type": "Release"},
                            "artifacts": [
                                {
                                    "name": rep_file.name,
                                    "kind": "report",
                                    "target": "x86_64-unknown-linux-gnu",
                                    "sha256": rep_sha,
                                    "path": rep_file.name,
                                }
                            ],
                            "required_suites": [
                                {
                                    "suite": "workspace-release-tests",
                                    "executable": "cargo test",
                                    "runner": "ubuntu-24.04",
                                    "passed": 5,
                                    "failed": 0,
                                    "skipped": 0,
                                    "skip_reasons": [],
                                }
                            ],
                            "suite_report_path": rep_file.name,
                            "evidence_refs": [],
                        }
                    ),
                    encoding="utf-8",
                )
                errs_empty_ev = check_arch_docs.check_candidate_manifest(
                    REPO_ROOT,
                    mp,
                    artifacts_dir=art_dir,
                    release_version="1.2.0-rc1",
                    expected_revision=rev,
                    gate_mode="rc-gate",
                    min_trust_floor_epoch=999999,
                    require_external_trust_floor=True,
                )
                self.assertTrue(
                    any("external trust floor rollback rejected" in e for e in errs_empty_ev),
                    errs_empty_ev,
                )

    def test_r5_03_r5_05_r10_002_suite_policy_cardinality_types_and_design_route(self) -> None:
        """R5-03, R5-05, R10-002: skip_reasons cardinality, non-string mandatory_suites, design route policy."""
        with tempfile.TemporaryDirectory(prefix="r5_suite_pol_") as td:
            root = Path(td) / "repo"
            art_dir = Path(td) / "dist"
            root.mkdir(parents=True)
            art_dir.mkdir(parents=True)
            rev = "c" * 40
            rep_file = art_dir / "verify-suite-counts.json"
            suites_data = [
                {"name": "workspace-release-tests", "passed": 10, "failed": 0, "skipped": 2},
                {"name": "sim-mode-a-tests", "passed": 5, "failed": 0, "skipped": 0},
                {"name": "uwcc-kernel-no-std-tests", "passed": 5, "failed": 0, "skipped": 0},
                {"name": "offline-tarball-smoke", "passed": 1, "failed": 0, "skipped": 0},
            ]
            rep_file.write_text(
                json.dumps({"schema_version": 1, "source_tree_sha": rev, "suites": suites_data}),
                encoding="utf-8",
            )
            rep_sha = hashlib.sha256(rep_file.read_bytes()).hexdigest()
            manifest = {
                "schema_version": 1,
                "release_version": "1.2.0-rc.1",
                "source_tree_sha": rev,
                "target_triple": "x86_64-unknown-linux-gnu",
                "features": ["default"],
                "toolchain": {"rust": "rustc 1.99.1", "cmake_build_type": "Release"},
                "artifacts": [
                    {
                        "name": rep_file.name,
                        "kind": "report",
                        "target": "x86_64-unknown-linux-gnu",
                        "sha256": rep_sha,
                        "path": rep_file.name,
                    }
                ],
                "required_suites": [
                    {
                        "suite": s["name"],
                        "executable": "cargo test",
                        "runner": "ubuntu-24.04",
                        "passed": s["passed"],
                        "failed": s["failed"],
                        "skipped": s["skipped"],
                        "skip_reasons": (
                            ["ignored: ha08_reproducible_core_benchmarks"]
                            if s["skipped"] > 0
                            else []
                        ),
                    }
                    for s in suites_data
                ],
                "suite_report_path": rep_file.name,
                "evidence_refs": [],
            }
            mp = art_dir / "candidate-manifest.json"
            mp.write_text(json.dumps(manifest), encoding="utf-8")

            # R5-03: skipped=2 with only 1 skip_reason MUST fail
            errs_card = check_arch_docs.check_candidate_manifest(
                root,
                mp,
                artifacts_dir=art_dir,
                release_version="1.2.0-rc.1",
                expected_revision=rev,
                gate_mode="rc-gate",
                enforce_suite_policy=True,
            )
            self.assertTrue(
                any("unique skip_reasons" in e for e in errs_card),
                errs_card,
            )

            # R5-05: non-string mandatory_suites in custom --suite-policy must return error, not TypeError
            bad_pol = Path(td) / "bad_policy.json"
            bad_pol.write_text(json.dumps({"rc-gate": {"mandatory_suites": [123]}}), encoding="utf-8")
            errs_type = check_arch_docs.check_candidate_manifest(
                root,
                mp,
                artifacts_dir=art_dir,
                release_version="1.2.0-rc.1",
                expected_revision=rev,
                gate_mode="rc-gate",
                enforce_suite_policy=True,
                suite_policy_path=bad_pol,
            )
            self.assertTrue(
                any("non-empty strings" in e for e in errs_type),
                errs_type,
            )

            # R10-002: design route (< 1.2.0) has a defined default suite policy
            pol_design, pol_errs = check_arch_docs._load_suite_policy("design", None)
            self.assertEqual(pol_errs, [])
            self.assertIsNotNone(pol_design)

    def test_r17_r5_f02_r5_f04_reused_components_scoping_and_skip_reason_whitespace(self) -> None:
        """R5-F02 & R5-F04: reused_components only authorizes component_digest; skip_reasons strips whitespace."""
        with tempfile.TemporaryDirectory(prefix="r17_r5_") as td:
            root = Path(td) / "repo"
            art_dir = Path(td) / "dist"
            (root / "evidence").mkdir(parents=True)
            art_dir.mkdir(parents=True)
            rev_cur = "a" * 40
            rev_old = "b" * 40

            ed_pub = "11" * 32
            ml_pub = "22" * 2592
            fp = check_arch_docs.compute_hybrid_key_fingerprint(ed_pub, ml_pub)
            ta_path = root / "evidence" / "trust_anchors.json"
            ta_path.write_text(
                json.dumps(
                    {
                        "schema_version": 3,
                        "registry_epoch": 2,
                        "trust_floor_epoch": 1,
                        "signers": [
                            {
                                "key_id": "signer-v1",
                                "algorithm": "hybrid-ed25519-ml-dsa-87",
                                "ed25519_public_key_hex": ed_pub,
                                "ml_dsa_87_public_key_hex": ml_pub,
                                "key_fingerprint_sha256": fp,
                                "status": "active",
                                "created_at_epoch": 1,
                                "expires_at_epoch": 100,
                            }
                        ],
                    }
                ),
                encoding="utf-8",
            )

            pkg_file = art_dir / "ucc-1.2.0.tar.gz"
            pkg_file.write_bytes(b"untested-tarball-payload")
            pkg_sha = hashlib.sha256(pkg_file.read_bytes()).hexdigest()

            reused_file = art_dir / "old-driver.bin"
            reused_file.write_bytes(b"reused-driver-binary")
            reused_sha = hashlib.sha256(reused_file.read_bytes()).hexdigest()

            rep_file = art_dir / "verify-suite-counts.json"
            rep_file.write_text(
                json.dumps(
                    {
                        "schema_version": 1,
                        "source_tree_sha": rev_cur,
                        "suites": [
                            {"name": "workspace-release-tests", "passed": 10, "failed": 0, "skipped": 2},
                            {"name": "sim-mode-a-tests", "passed": 5, "failed": 0, "skipped": 0},
                            {"name": "uwcc-kernel-no-std-tests", "passed": 5, "failed": 0, "skipped": 0},
                            {"name": "offline-tarball-smoke", "passed": 1, "failed": 0, "skipped": 0},
                        ],
                    }
                ),
                encoding="utf-8",
            )
            rep_sha = hashlib.sha256(rep_file.read_bytes()).hexdigest()

            cur_ev = root / "evidence" / "cur.evidence.json"
            cur_ev.write_text(
                json.dumps(
                    {
                        "schema_version": 3,
                        "signature_algorithm": "hybrid-ed25519-ml-dsa-87",
                        "requirement_id": "STAND.DRIVER",
                        "target_release": "1.2.0",
                        "workflow": "release.yml",
                        "status": "passed",
                        "release_revision": rev_cur,
                        "artifact_path": rep_file.name,
                        "artifact_sha256": rep_sha,
                        "signer_key_id": "signer-v1",
                        "ed25519_signature_hex": "33" * 64,
                        "ml_dsa_87_signature_hex": "44" * 4627,
                    }
                ),
                encoding="utf-8",
            )

            old_ev = root / "evidence" / "old.evidence.json"
            old_ev.write_text(
                json.dumps(
                    {
                        "schema_version": 3,
                        "signature_algorithm": "hybrid-ed25519-ml-dsa-87",
                        "requirement_id": "STAND.TIER2",
                        "target_release": "1.1.0",
                        "workflow": "release.yml",
                        "status": "passed",
                        "release_revision": rev_old,
                        "artifact_path": reused_file.name,
                        "artifact_sha256": reused_sha,
                        "component_digest": reused_sha,
                        "subject_digests": [pkg_sha],
                        "signer_key_id": "signer-v1",
                        "ed25519_signature_hex": "55" * 64,
                        "ml_dsa_87_signature_hex": "66" * 4627,
                    }
                ),
                encoding="utf-8",
            )

            # 1. R5-F02: reused_components old.evidence.json with subject_digests=[pkg_sha] MUST NOT cover pkg_file
            manifest = {
                "schema_version": 1,
                "release_version": "1.2.0",
                "source_tree_sha": rev_cur,
                "target_triple": "x86_64-unknown-linux-gnu",
                "features": ["default"],
                "toolchain": {"rust": "rustc 1.99.1", "cmake_build_type": "Release"},
                "artifacts": [
                    {
                        "name": pkg_file.name,
                        "kind": "tarball",
                        "target": "x86_64-unknown-linux-gnu",
                        "sha256": pkg_sha,
                        "path": pkg_file.name,
                    },
                    {
                        "name": reused_file.name,
                        "kind": "binary",
                        "target": "x86_64-unknown-linux-gnu",
                        "sha256": reused_sha,
                        "path": reused_file.name,
                    },
                    {
                        "name": rep_file.name,
                        "kind": "report",
                        "target": "x86_64-unknown-linux-gnu",
                        "sha256": rep_sha,
                        "path": rep_file.name,
                    },
                ],
                "required_suites": [
                    {
                        "suite": "workspace-release-tests",
                        "executable": "cargo test",
                        "runner": "ubuntu-24.04",
                        "passed": 10,
                        "failed": 0,
                        "skipped": 2,
                        "skip_reasons": [
                            "ignored: ha08_reproducible_core_benchmarks",
                            "ignored: ha08_reproducible_core_benchmarks ",
                        ],
                    },
                    {
                        "suite": "sim-mode-a-tests",
                        "executable": "cargo test",
                        "runner": "ubuntu-24.04",
                        "passed": 5,
                        "failed": 0,
                        "skipped": 0,
                        "skip_reasons": [],
                    },
                    {
                        "suite": "uwcc-kernel-no-std-tests",
                        "executable": "cargo test",
                        "runner": "ubuntu-24.04",
                        "passed": 5,
                        "failed": 0,
                        "skipped": 0,
                        "skip_reasons": [],
                    },
                    {
                        "suite": "offline-tarball-smoke",
                        "executable": "smoke",
                        "runner": "ubuntu-24.04",
                        "passed": 1,
                        "failed": 0,
                        "skipped": 0,
                        "skip_reasons": [],
                    },
                ],
                "suite_report_path": rep_file.name,
                "evidence_refs": ["evidence/cur.evidence.json"],
                "reused_components": [
                    {
                        "component_id": "old-driver",
                        "component_digest": reused_sha,
                        "source_tree_sha": rev_old,
                        "evidence_ref": "evidence/old.evidence.json",
                        "equivalence_basis": "bit-identical driver artifact",
                    }
                ],
            }
            mp = art_dir / "candidate-manifest.json"
            mp.write_text(json.dumps(manifest), encoding="utf-8")

            with mock.patch.object(
                check_arch_docs, "_verify_hybrid_pqc_signature_detailed", return_value=(True, "")
            ):
                errs = check_arch_docs.check_candidate_manifest(
                    root,
                    mp,
                    artifacts_dir=art_dir,
                    release_version="1.2.0",
                    expected_revision=rev_cur,
                    gate_mode="release-gate",
                    enforce_suite_policy=True,
                    require_payload_coverage=True,
                    min_trust_floor_epoch=1,
                    require_external_trust_floor=True,
                )
            # R5-F02: pkg_file must still be reported uncovered, while reused_file IS covered
            self.assertTrue(
                any("promoted payload `ucc-1.2.0.tar.gz`" in e and "not covered" in e for e in errs),
                errs,
            )
            self.assertFalse(
                any("promoted payload `old-driver.bin`" in e for e in errs),
                errs,
            )
            # R5-F04: trailing-space duplicate skip_reason must fail unique cardinality check
            self.assertTrue(
                any("only 1 unique skip_reasons (expected >= 2)" in e for e in errs),
                errs,
            )

            # 2. Positive UCC-19 path: when cur.evidence.json attests pkg_sha via tested_subject_sha256,
            #    and skip_reasons has 2 distinct reasons, check_candidate_manifest returns []!
            cur_ev_pos = json.loads(cur_ev.read_text(encoding="utf-8"))
            cur_ev_pos["tested_subject_sha256"] = pkg_sha
            cur_ev.write_text(json.dumps(cur_ev_pos), encoding="utf-8")
            manifest["required_suites"][0]["skip_reasons"] = [
                "ignored: ha08_reproducible_core_benchmarks",
                "ignored: ha08_reproducible_core_benchmarks (case 2)",
            ]
            mp.write_text(json.dumps(manifest), encoding="utf-8")
            with mock.patch.object(
                check_arch_docs, "_verify_hybrid_pqc_signature_detailed", return_value=(True, "")
            ):
                errs_pos = check_arch_docs.check_candidate_manifest(
                    root,
                    mp,
                    artifacts_dir=art_dir,
                    release_version="1.2.0",
                    expected_revision=rev_cur,
                    gate_mode="release-gate",
                    enforce_suite_policy=True,
                    require_payload_coverage=True,
                    min_trust_floor_epoch=1,
                    require_external_trust_floor=True,
                )
            self.assertEqual(errs_pos, [], errs_pos)


    def test_r5_aud_01_03_cli_rejects_orphan_candidate_flags_and_empty_paths(self) -> None:
        # R5-AUD-01: candidate-manifest-only flags must fail with exit code 2 without --candidate-manifest
        for extra in (
            ["--enforce-suite-policy"],
            ["--suite-policy", "/nonexistent/policy.json"],
            ["--require-payload-coverage"],
        ):
            for mode_args in (
                ["--mode", "design"],
                ["--mode", "rc-gate"],
                ["--mode", "release-gate", "--target-release", "1.2.0"],
            ):
                with self.assertRaises(SystemExit) as ctx:
                    with mock.patch("sys.stderr", new_callable=io.StringIO):
                        check_arch_docs.main(["--repo-root", str(REPO_ROOT), *mode_args, *extra])
                self.assertEqual(ctx.exception.code, 2, f"expected argparse exit 2 for {mode_args} {extra}")

        # R5-AUD-03: empty/whitespace --trust-floor-file and --suite-policy must fail with exit code 2
        for bad_args in (
            ["--repo-root", str(REPO_ROOT), "--mode", "design", "--trust-floor-file", ""],
            ["--repo-root", str(REPO_ROOT), "--mode", "design", "--trust-floor-file", "   "],
            [
                "--repo-root",
                str(REPO_ROOT),
                "--mode",
                "rc-gate",
                "--candidate-manifest",
                "m.json",
                "--suite-policy",
                "",
            ],
            [
                "--repo-root",
                str(REPO_ROOT),
                "--mode",
                "rc-gate",
                "--candidate-manifest",
                "m.json",
                "--suite-policy",
                "   ",
            ],
        ):
            with self.assertRaises(SystemExit) as ctx:
                with mock.patch("sys.stderr", new_callable=io.StringIO):
                    check_arch_docs.main(bad_args)
            self.assertEqual(ctx.exception.code, 2, f"expected argparse exit 2 for {bad_args}")

    @unittest.skipIf(os.name == "nt", "symlinks may require elevated privileges on Windows")
    def test_r5_aud_02_in_repo_trust_anchors_rejects_symlinks(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            (root / "evidence").mkdir()
            (root / "other").mkdir()
            real_ta = root / "other" / "anchors.json"
            real_ta.write_text("{}", encoding="utf-8")
            (root / "evidence" / "trust_anchors.json").symlink_to(Path("../other/anchors.json"))
            self.assertIsNone(check_arch_docs._resolve_in_repo_trust_anchors(root))

            # Even a symlink inside evidence/ must be rejected
            (root / "evidence" / "trust_anchors.json").unlink()
            local_ta = root / "evidence" / "real_anchors.json"
            local_ta.write_text("{}", encoding="utf-8")
            (root / "evidence" / "trust_anchors.json").symlink_to(Path("real_anchors.json"))
            self.assertIsNone(check_arch_docs._resolve_in_repo_trust_anchors(root))

    def test_r10_001_git_archive_payload_covered_by_out_of_band_evidence_dir(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td) / "repo"
            root.mkdir()
            (root / ".gitattributes").write_text("evidence/ export-ignore\n", encoding="utf-8")
            (root / "src.txt").write_text("hello ucc 1.2.0\n", encoding="utf-8")
            (root / "evidence").mkdir()
            shutil.copy2(REPO_ROOT / "evidence" / "trust_anchors.json", root / "evidence" / "trust_anchors.json")
            clean_git_env = check_arch_docs._clean_git_env()
            subprocess.run(["git", "init", "-q"], cwd=root, env=clean_git_env, check=True)
            subprocess.run(["git", "config", "user.email", "test@example.com"], cwd=root, env=clean_git_env, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=root, env=clean_git_env, check=True)
            subprocess.run(["git", "add", "."], cwd=root, env=clean_git_env, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=root, env=clean_git_env, check=True)
            rev_head = subprocess.check_output(
                ["git", "-C", str(root), "rev-parse", "HEAD"], text=True, env=clean_git_env
            ).strip()

            art_dir = Path(td) / "dist"
            art_dir.mkdir()
            tar_bytes = subprocess.check_output(
                ["git", "-C", str(root), "archive", "--format=tar", "--prefix=ucc-1.2.0/", "HEAD"],
                env=clean_git_env,
            )
            tarball = art_dir / "ucc-1.2.0.tar.gz"
            tarball.write_bytes(tar_bytes)
            tar_sha = hashlib.sha256(tar_bytes).hexdigest()

            suite_names = (
                "workspace-release-tests",
                "sim-mode-a-tests",
                "uwcc-kernel-no-std-tests",
                "offline-tarball-smoke",
            )
            suite_report = art_dir / "verify-suite-counts.json"
            suite_report.write_text(
                json.dumps(
                    {
                        "schema_version": 1,
                        "source_tree_sha": rev_head,
                        "suites": [
                            {"name": s, "passed": 5, "failed": 0, "skipped": 0}
                            for s in suite_names
                        ],
                    }
                ),
                encoding="utf-8",
            )
            suite_sha = hashlib.sha256(suite_report.read_bytes()).hexdigest()

            # Out-of-band evidence directory holds signed payload attestation referencing tar_sha
            oob_dir = Path(td) / "oob-evidence"
            oob_dir.mkdir()
            report_file = oob_dir / "payload_report.json"
            report_file.write_text(json.dumps({"tarball": tar_sha}), encoding="utf-8")
            report_sha = hashlib.sha256(report_file.read_bytes()).hexdigest()

            ta = json.loads((root / "evidence" / "trust_anchors.json").read_text(encoding="utf-8"))
            signer = ta["signers"][0]
            oob_ev = {
                "schema_version": 3,
                "requirement_id": "RELEASE.PAYLOAD",
                "target_release": "1.2.0",
                "workflow": signer["allowed_workflows"][0],
                "status": "passed",
                "release_revision": rev_head,
                "tested_source_tree_sha": rev_head,
                "tested_subject_sha256": tar_sha,
                "subject_digests": [tar_sha],
                "artifact_path": "payload_report.json",
                "artifact_sha256": report_sha,
                "signer_key_id": signer["key_id"],
                "signature_algorithm": "hybrid-ed25519-ml-dsa-87",
                "ed25519_signature_hex": "11" * 64,
                "ml_dsa_87_signature_hex": "22" * 4627,
            }
            (oob_dir / "RELEASE.PAYLOAD.evidence.json").write_text(
                json.dumps(oob_ev), encoding="utf-8"
            )

            manifest = {
                "schema_version": 1,
                "release_version": "1.2.0",
                "source_tree_sha": rev_head,
                "target_triple": "x86_64-unknown-linux-gnu",
                "features": ["default"],
                "toolchain": {"rust": "1.99.1", "cmake_build_type": "Release"},
                "suite_report_path": "verify-suite-counts.json",
                "artifacts": [
                    {
                        "name": "ucc-1.2.0.tar.gz",
                        "kind": "tarball",
                        "target": "x86_64-unknown-linux-gnu",
                        "sha256": tar_sha,
                        "path": "ucc-1.2.0.tar.gz",
                    },
                    {
                        "name": "verify-suite-counts.json",
                        "kind": "report",
                        "target": "x86_64-unknown-linux-gnu",
                        "sha256": suite_sha,
                        "path": "verify-suite-counts.json",
                    },
                ],
                "required_suites": [
                    {
                        "suite": s,
                        "executable": "cargo test",
                        "runner": "ubuntu-24.04",
                        "passed": 5,
                        "failed": 0,
                        "skipped": 0,
                        "skip_reasons": [],
                    }
                    for s in suite_names
                ],
                "evidence_refs": ["evidence/RELEASE.PAYLOAD.evidence.json"],
            }
            mp = art_dir / "candidate-manifest.json"
            mp.write_text(json.dumps(manifest), encoding="utf-8")

            with mock.patch.object(
                check_arch_docs, "_verify_hybrid_pqc_signature_detailed", return_value=(True, "")
            ):
                errs = check_arch_docs.check_candidate_manifest(
                    root,
                    mp,
                    artifacts_dir=art_dir,
                    evidence_dir=oob_dir,
                    release_version="1.2.0",
                    expected_revision=rev_head,
                    gate_mode="release-gate",
                    enforce_suite_policy=True,
                    require_payload_coverage=True,
                    min_trust_floor_epoch=1,
                    require_external_trust_floor=True,
                )
            self.assertEqual(errs, [], errs)


    def test_r5_aud_101_cli_rejects_empty_or_whitespace_repo_root(self) -> None:
        for bad_root in ("", "   ", "\t"):
            buf = io.StringIO()
            with contextlib.redirect_stderr(buf), self.assertRaises(SystemExit) as ctx:
                check_arch_docs.main(["--repo-root", bad_root, "--mode", "design"])
            self.assertEqual(ctx.exception.code, 2, f"Expected argparse exit 2 for --repo-root {bad_root!r}")
            self.assertIn("--repo-root", buf.getvalue())

    def test_r7_002_oob_flat_gh_release_download_artifact_overrides_stale_in_repo(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td) / "repo"
            (root / "evidence" / "artifacts").mkdir(parents=True)
            stale = root / "evidence" / "artifacts" / "stand_driver_vm_report.json"
            stale.write_text('{"stale": true}\n', encoding="utf-8")

            oob_dir = Path(td) / "oob"
            oob_dir.mkdir()
            # GitHub Release `gh release download` writes flat asset filenames without subdirectories.
            fresh = oob_dir / "stand_driver_vm_report.json"
            fresh.write_text('{"fresh": true}\n', encoding="utf-8")

            resolved = check_arch_docs._resolve_evidence_artifact_file(
                root,
                "evidence/artifacts/stand_driver_vm_report.json",
                evidence_dir=oob_dir,
                from_evidence_dir=True,
            )
            self.assertEqual(resolved, fresh.resolve())

            # Symlink in flat oob_dir must still be rejected (fail-closed)
            if os.name != "nt":
                fresh.unlink()
                outside = Path(td) / "outside.json"
                outside.write_text('{"evil": true}\n', encoding="utf-8")
                fresh.symlink_to(outside)
                resolved_sym = check_arch_docs._resolve_evidence_artifact_file(
                    root,
                    "evidence/artifacts/stand_driver_vm_report.json",
                    evidence_dir=oob_dir,
                    from_evidence_dir=True,
                )
                self.assertIsNone(resolved_sym)


    def test_r5_round21_evidence_dir_fail_closed_normalization_and_strict_json(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td) / "repo"
            (root / "evidence" / "artifacts").mkdir(parents=True)
            in_repo_ev = root / "evidence" / "STAND.X.evidence.json"
            in_repo_ev.write_text('{"stale": true}\n', encoding="utf-8")
            in_repo_art = root / "evidence" / "artifacts" / "rep.json"
            in_repo_art.write_text('{"stale": true}\n', encoding="utf-8")

            oob_dir = Path(td) / "oob"
            oob_dir.mkdir()
            oob_ev = oob_dir / "STAND.X.evidence.json"
            oob_ev.write_text('{"fresh": true}\n', encoding="utf-8")
            oob_art = oob_dir / "rep.json"
            oob_art.write_text('{"fresh": true}\n', encoding="utf-8")

            # R5-P2-2: unnormalized paths must still resolve to oob_dir, not stale in-repo
            resolved_ev, from_oob = check_arch_docs._resolve_evidence_file(
                root, "evidence//STAND.X.evidence.json", oob_dir
            )
            self.assertEqual(resolved_ev, oob_ev.resolve())
            self.assertTrue(from_oob)
            for rel in ("evidence/artifacts//rep.json", "evidence/artifacts/./rep.json"):
                resolved_art = check_arch_docs._resolve_evidence_artifact_file(
                    root, rel, evidence_dir=oob_dir, from_evidence_dir=True
                )
                self.assertEqual(resolved_art, oob_art.resolve())

            # R5-P2-1: symlink in oob_dir must fail closed (None), not fall back to stale in-repo
            outside = Path(td) / "outside.json"
            outside.write_text('{"evil": true}\n', encoding="utf-8")
            if os.name != "nt":
                oob_ev.unlink()
                oob_ev.symlink_to(outside)
                sym_ev, sym_oob = check_arch_docs._resolve_evidence_file(
                    root, "evidence/STAND.X.evidence.json", oob_dir
                )
                self.assertIsNone(sym_ev)
                self.assertTrue(sym_oob)

            # R5-P1-1: missing or non-dir --evidence-dir fails closed in CLI
            missing_dir = Path(td) / "does-not-exist"
            err_buf = io.StringIO()
            with contextlib.redirect_stderr(err_buf):
                rc_missing = check_arch_docs.main(["--mode", "rc-gate", "--evidence-dir", str(missing_dir)])
            self.assertEqual(rc_missing, 1)
            self.assertIn("--evidence-dir", err_buf.getvalue())

            err_buf2 = io.StringIO()
            with contextlib.redirect_stderr(err_buf2):
                rc_file = check_arch_docs.main(["--mode", "rc-gate", "--evidence-dir", str(outside)])
            self.assertEqual(rc_file, 1)

            # R5-P3-2: --min-trust-floor-epoch <= 0 and NUL byte in CLI paths fail with exit 2
            for bad_args in (
                ["--mode", "design", "--min-trust-floor-epoch", "0"],
                ["--mode", "design", "--repo-root", "bad\x00path"],
            ):
                err_buf3 = io.StringIO()
                with contextlib.redirect_stderr(err_buf3), self.assertRaises(SystemExit) as ctx:
                    check_arch_docs.main(bad_args)
                self.assertEqual(ctx.exception.code, 2)

            # R4-P3-4: strict JSON rejects duplicate keys and NaN/Infinity
            with self.assertRaises(ValueError):
                check_arch_docs._loads_strict_json('{"a": 1, "a": 2}')
            with self.assertRaises(ValueError):
                check_arch_docs._loads_strict_json('{"x": NaN}')



@unittest.skipIf(os.name == "nt", "POSIX O_NOFOLLOW/ELOOP/EINVAL semantics")
class TestBoundedAndNofollowIo(unittest.TestCase):
    def test_external_trust_floor_rejects_symlink_ancestor(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            real = root / "real"
            real.mkdir()
            (real / "epoch").write_text("12", encoding="utf-8")
            alias = root / "alias"
            alias.symlink_to(real, target_is_directory=True)
            epoch, errors = check_arch_docs._resolve_external_trust_floor(
                trust_floor_file=alias / "epoch", require_external_trust_floor=True
            )
            self.assertIsNone(epoch)
            self.assertTrue(any("invalid external trust floor" in e for e in errors), errors)

    def test_cli_trust_floor_file_rejects_symlink_via_main(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            real = root / "real_floor.txt"
            real.write_text("12", encoding="utf-8")
            link = root / "link_floor.txt"
            link.symlink_to(real)
            manifest = root / "candidate.json"
            manifest.write_text("{}", encoding="utf-8")
            rc = check_arch_docs.main(
                [
                    "--repo-root",
                    str(root),
                    "--mode",
                    "release-gate",
                    "--candidate-manifest",
                    str(manifest),
                    "--trust-floor-file",
                    str(link),
                    "--require-external-trust-floor",
                ]
            )
            self.assertNotEqual(rc, 0)

    def test_cli_suite_policy_rejects_symlink_via_main(self) -> None:
        import contextlib

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            real = root / "real_policy.json"
            real.write_text(
                '{"release-gate": {"mandatory_suites": ["unit"]}}',
                encoding="utf-8",
            )
            link = root / "link_policy.json"
            link.symlink_to(real)
            manifest = root / "candidate.json"
            manifest.write_text("{}", encoding="utf-8")
            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr):
                rc = check_arch_docs.main(
                    [
                        "--repo-root",
                        str(root),
                        "--mode",
                        "release-gate",
                        "--candidate-manifest",
                        str(manifest),
                        "--enforce-suite-policy",
                        "--suite-policy",
                        str(link),
                    ]
                )
            self.assertNotEqual(rc, 0)
            err = stderr.getvalue().lower()
            self.assertTrue(
                "symbolic link" in err or "symlink" in err or "too many levels" in err,
                err,
            )

    def test_read_text_bounded_rejects_symlink_dir_and_oversized(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            real = root / "real.txt"
            real.write_text("hello", encoding="utf-8")
            link = root / "link.txt"
            link.symlink_to(real)
            subdir = root / "dir"
            subdir.mkdir()

            self.assertEqual(check_arch_docs._read_text_bounded(real, disallow_symlink=True), "hello")
            with self.assertRaises(OSError):
                check_arch_docs._read_text_bounded(link, disallow_symlink=True)
            with self.assertRaises(OSError):
                check_arch_docs._read_text_bounded(subdir, disallow_symlink=True)
            with self.assertRaisesRegex(OSError, "safety bound"):
                check_arch_docs._read_text_bounded(real, max_bytes=3)

    def test_sha256_regular_file_nofollow_rejects_symlink_and_dir(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            real = root / "art.bin"
            real.write_bytes(b"payload")
            link = root / "art.link"
            link.symlink_to(real)
            subdir = root / "subdir"
            subdir.mkdir()

            digest = check_arch_docs._sha256_regular_file_nofollow(real)
            self.assertEqual(digest, hashlib.sha256(b"payload").hexdigest())
            with self.assertRaises(OSError) as link_ctx:
                check_arch_docs._sha256_regular_file_nofollow(link)
            self.assertEqual(link_ctx.exception.errno, errno.ELOOP)
            with self.assertRaises(OSError) as dir_ctx:
                check_arch_docs._sha256_regular_file_nofollow(subdir)
            self.assertEqual(dir_ctx.exception.errno, errno.EINVAL)
            if hasattr(os, "mkfifo"):
                fifo = root / "pipe.fifo"
                os.mkfifo(fifo)
                with self.assertRaises(OSError) as fifo_read_ctx:
                    check_arch_docs._read_text_bounded(fifo, disallow_symlink=True)
                self.assertNotIsInstance(fifo_read_ctx.exception, FileNotFoundError)
                self.assertIn("regular file", str(fifo_read_ctx.exception))
                with self.assertRaises(OSError) as fifo_sha_ctx:
                    check_arch_docs._sha256_regular_file_nofollow(fifo)
                self.assertEqual(fifo_sha_ctx.exception.errno, errno.EINVAL)


    def test_round55_check_repo_consistency_rejects_dangling_symlink(self) -> None:
        """R6-55-P3-1: dangling symlink at README.md must fail closed in check_repo_consistency."""
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            for rel in (
                check_arch_docs.PLAN_REL,
                check_arch_docs.M16_REL,
                check_arch_docs.MIGRATION_REL,
                check_arch_docs.AGENTS_REL,
                check_arch_docs.TRACEABILITY_REL,
                "docs/architecture/ARCHITECTURE_CONTRACTS.md",
                "docs/architecture/FINAL_ROADMAP.md",
                "docs/architecture/CONSISTENCY_AUDIT_REGISTRY.md",
                "docs/architecture/TARGET_ARCHITECTURE.md",
                "docs/architecture/FEASIBILITY_AND_PROOF_MATRIX.md",
                "docs/architecture/TECHNOLOGY_DECISIONS.md",
            ):
                p = repo / rel
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text("# stub\n", encoding="utf-8")
            (repo / "README.md").symlink_to(repo / "nonexistent_target.md")
            errors = check_arch_docs.check_repo_consistency(repo)
            self.assertTrue(
                any("README.md" in e and ("symlink" in e.lower() or "unable to read" in e.lower() or "eloop" in e.lower() or "too many levels" in e.lower()) for e in errors),
                f"expected dangling symlink error for README.md, got: {errors}",
            )

    def test_phase2_rc_gate_fail_closed_revision_and_verifier(self) -> None:
        """Phase 2: rc-gate MUST fail closed when ucc-e6-verify is missing or revision mismatches."""
        with tempfile.TemporaryDirectory(prefix="phase2_rc_fc_") as td:
            repo = Path(td) / "repo"
            _copy_minimal_repo_fixture(repo)
            sample_ev = json.loads((repo / "evidence" / "M16.CORE.evidence.json").read_text(encoding="utf-8"))
            fixture_sha = sample_ev.get("tested_source_tree_sha") or sample_ev["source_tree_sha"]

            # 1. Missing verifier without UCC_E6_VERIFY_BIN or --pqc-verifier MUST fail closed.
            clean_env = {k: v for k, v in os.environ.items() if k != "UCC_E6_VERIFY_BIN"}
            with mock.patch.dict(os.environ, clean_env, clear=True), mock.patch.object(
                check_arch_docs, "_resolve_pqc_verifier_cmd", return_value=None
            ):
                errs_no_bin = check_arch_docs.check_repo_consistency(
                    repo,
                    mode="rc-gate",
                    expected_revision=fixture_sha,
                )
            self.assertTrue(
                any("ucc-e6-verify" in e and "RC-gate evidence check" in e for e in errs_no_bin),
                errs_no_bin,
            )

            # 2. Mismatched expected_revision MUST fail closed even if signature verifier succeeds.
            with mock.patch.object(
                check_arch_docs, "_verify_hybrid_pqc_signature_detailed", return_value=(True, None)
            ):
                errs_bad_rev = check_arch_docs.check_repo_consistency(
                    repo,
                    mode="rc-gate",
                    expected_revision="0" * 40,
                )
            self.assertTrue(
                any("RC-gate evidence check" in e and "!= expected" in e for e in errs_bad_rev),
                errs_bad_rev,
            )

if __name__ == "__main__":
    unittest.main()
