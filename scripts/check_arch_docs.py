#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Automated consistency checker (K-1) & release evidence gate for UCC architecture docs."""

from __future__ import annotations

import argparse
import errno
import hashlib
import json
import os
import stat
from pathlib import Path, PurePosixPath
from typing import Any
import posixpath
import re
import struct
import subprocess
import sys
import tomllib
import zlib

SCRIPT_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPT_DIR))

import badge_stats  # noqa: E402

PLAN_REL = "docs/architecture/UCC_V1_1_TO_V2_0_MASTER_PLAN.md"
M16_REL = "docs/architecture/M16_ARCHITECTURE_PLAN_V1_1.md"
MIGRATION_REL = "docs/rust/MIGRATION_PLAN.md"
AGENTS_REL = "AGENTS.md"
TRACEABILITY_REL = "docs/architecture/REQUIREMENTS_TRACEABILITY.toml"
CONTRACTS_REL = "docs/architecture/ARCHITECTURE_CONTRACTS.md"
ROADMAP_REL = "docs/architecture/FINAL_ROADMAP.md"
AUDIT_REGISTRY_REL = "docs/architecture/CONSISTENCY_AUDIT_REGISTRY.md"
XTASK_MAIN_REL = "crates/xtask/src/arch_check/mod.rs"
OLD_PLAN_NAME = "UCC_V1_1_TO_V2_0_MASTER_PLAN_V4_1.md"

MANDATORY_FILES = (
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
)

# Locked baseline of all 75 approved mandatory requirement IDs (ARB v4.4 + V2.THERMAL.PID).
# Removing or silently renaming any ID MUST fail K-1.
APPROVED_REQUIREMENT_IDS: frozenset[str] = frozenset(
    {
        "M16.ARBITER",
        "M16.CLI",
        "M16.CORE",
        "M16.IPC",
        "M16.LEASES",
        "M16.LINUX-DEADMAN",
        "M16.MIGRATE",
        "M16.PORTS",
        "M16.STATE",
        "M16.TRANS",
        "M16.WIN-PREVIEW-SAFETY",
        "STAND.ANALYZE",
        "STAND.CAL",
        "STAND.CANARY",
        "STAND.COVERAGE",
        "STAND.DIFF",
        "STAND.DRIVER",
        "STAND.ENVELOPE",
        "STAND.EVIDENCE",
        "STAND.FAULTS",
        "STAND.GRAPH",
        "STAND.GUI",
        "STAND.INGEST",
        "STAND.INPUT",
        "STAND.INTEGRATION",
        "STAND.ISOLATION",
        "STAND.LINUX",
        "STAND.MODE-A",
        "STAND.MODE-B",
        "STAND.MODE-C",
        "STAND.ORACLE",
        "STAND.PERIPH",
        "STAND.PLANT",
        "STAND.PM",
        "STAND.REPLAY",
        "STAND.SNAPSHOT",
        "STAND.SPEC",
        "STAND.TIER0",
        "STAND.TIER1",
        "STAND.TIER2",
        "STAND.TIME-TRAVEL",
        "STAND.TOOLS",
        "STAND.TRACE",
        "STAND.TRUSTED-E6",
        "STAND.TUI",
        "STAND.VERIFY",
        "STAND.WINDOWS",
        "V2.AUTOMATION",
        "V2.BINDING",
        "V2.D3COLD",
        "V2.GUI.EDITORS",
        "V2.GUI.PLUGIN",
        "V2.GUI.RUST",
        "V2.GUI.UX",
        "V2.HARDWARE",
        "V2.INPUT",
        "V2.MIGRATE",
        "V2.PERF",
        "V2.PERIPHERALS",
        "V2.PLUGIN.BROKER",
        "V2.PLUGIN.DECL",
        "V2.PLUGIN.EXTERNAL",
        "V2.PLUGIN.HOST",
        "V2.PLUGIN.NATIVE",
        "V2.PLUGIN.PACKAGES",
        "V2.PLUGIN.WASM",
        "V2.RELEASE",
        "V2.SDK",
        "V2.SDK.DOGFOOD",
        "V2.TABLET",
        "V2.THERMAL.PID",
        "V2.WIN.FAN",
        "V2.WIN.HW",
        "V2.WIN.PACKAGE",
        "V2.WINDOWS.L6",
    }
)

RELEASE_ORDER = {"1.2.0": 1, "1.3.0": 2, "2.0.0": 3}
ALLOWED_REQUIREMENT_STATUSES: frozenset[str] = frozenset(
    {"open", "in_progress", "blocked", "verified"}
)
ALLOWED_EVIDENCE_STATUSES: frozenset[str] = frozenset(
    {"required", "pending", "blocked", "verified"}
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
    "Tripped",
    "AutoVerified",
    "ManualArmed",
}

FORBIDDEN_CONTRADICTION_PHRASES = (
    "Матрица усечения `Phase 0b No-Go",
    "Удаляется из §5.1",
    "остаются полностью нетронутыми ровно",
    "UWCC_HB_CLAIM",
    "floor(T)",
    "Уровень B (базовый, работает на всех бэкендах)",
    "автоматическим fallback на сериализованный read-before-compensate",
)

# Evidence path prefixes that point to planning docs, NOT verifiable release evidence.
FAKE_OR_DOC_ONLY_EVIDENCE_MARKERS = (
    "docs/architecture/",
    "docs/rust/",
)

DOC_PATH_SUFFIX_RE = re.compile(r"\.md\b", flags=re.IGNORECASE)

# Firmware/AML Leak-Guard (B5 / C07) policy constants
LEAK_GUARD_FORBIDDEN_EXTENSIONS: frozenset[str] = frozenset(
    {
        ".rom",
        ".bin",
        ".dsl",
        ".aml",
        ".dat",
        ".fd",
        ".cap",
        ".bio",
        ".efi",
        ".fv",
        ".fw",
        ".hex",
        ".ihex",
        ".srec",
        ".img",
        ".raw",
        ".ec",
        ".dump",
        ".zip",
        ".gz",
        ".xz",
        ".zst",
        ".tar",
        ".7z",
        ".bz2",
        ".lz4",
        ".lzma",
        ".rar",
        ".cab",
    }
)
LEAK_GUARD_MAX_BINARY_BYTES = 64 * 1024  # 64 KiB
LEAK_GUARD_ALLOWED_BINARY_DIRS: tuple[str, ...] = (
    "screenshots/",
    "docs/screenshots/",
    "docs/design/",
    "packaging/",
    "assets/",
    "icons/",
)
# Explicit narrow allowlist for Phase A/B1 UI design artifacts (still scanned for ACPI/ASL).
LEAK_GUARD_ALLOWED_DESIGN_ASSETS: frozenset[str] = frozenset(
    {
        "docs/design/UCC-Phase-A.zip",
        "docs/design/v2-phase-b1/threads.mp4",
    }
)
LEAK_GUARD_ALLOWED_IMAGE_EXTENSIONS: frozenset[str] = frozenset(
    {".png", ".jpg", ".jpeg", ".webp", ".ico", ".icns"}
)
LEAK_GUARD_CLEANROOM_PREFIX = "tools/cleanroom-stubs/"
LEAK_GUARD_CLEANROOM_MAX_BYTES = 16 * 1024  # strict < 16 KiB
_ASCII_LOWER_TABLE = bytes.maketrans(b"ABCDEFGHIJKLMNOPQRSTUVWXYZ", b"abcdefghijklmnopqrstuvwxyz")
_IASL_COMMENT_RE = re.compile(
    rb'"(?:\\.|[^"\\\r\n])*"|\'(?:\\.|[^\'\\\r\n])\'|//[^\r\n]*|/\*.*?\*/',
    re.DOTALL,
)
_IASL_RAW_COMMENT_RE = re.compile(rb"//[^\r\n]*|/\*.*?\*/", re.DOTALL)
_DEFINITION_BLOCK_LOWER_RE = re.compile(rb"\bdefinitionblock\s*\(")
_OPERATION_REGION_EC_LOWER_RE = re.compile(
    rb"\boperationregion\s*\([^,)]*,\s*(?:embeddedcontrol|0x0*3|0*3)\b"
)
ACPI_TABLE_TEXT_RE = re.compile(rb"\b(?:DSDT|SSDT)\b", re.IGNORECASE)
ACPI_TABLE_SIGNATURES: tuple[bytes, ...] = (b"DSDT", b"SSDT", b"FACP")
ACPI_MAX_PLAUSIBLE_TABLE_LEN = 16 * 1024 * 1024  # 16 MiB
PNG_STANDARD_CHUNK_TYPES: frozenset[bytes] = frozenset(
    {
        b"IHDR",
        b"PLTE",
        b"IDAT",
        b"IEND",
        b"tRNS",
        b"cHRM",
        b"gAMA",
        b"iCCP",
        b"sBIT",
        b"sRGB",
        b"tEXt",
        b"zTXt",
        b"iTXt",
        b"bKGD",
        b"hIST",
        b"pHYs",
        b"sPLT",
        b"tIME",
        b"eXIf",
        b"cICP",
        b"mDCv",
        b"cLLi",
    }
)
PNG_FIXED_CHUNK_SIZES: dict[bytes, int] = {
    b"gAMA": 4,
    b"cHRM": 32,
    b"sRGB": 1,
    b"pHYs": 9,
    b"tIME": 7,
    b"cICP": 4,
    b"mDCv": 24,
    b"cLLi": 8,
}
PNG_METADATA_CHUNK_TYPES: frozenset[bytes] = frozenset(
    {b"tEXt", b"zTXt", b"iTXt", b"eXIf", b"iCCP", b"sPLT"}
)
PNG_COLOR_TYPE_CHANNELS_AND_DEPTHS: dict[int, tuple[int, frozenset[int]]] = {
    0: (1, frozenset({1, 2, 4, 8, 16})),
    2: (3, frozenset({8, 16})),
    3: (1, frozenset({1, 2, 4, 8})),
    4: (2, frozenset({8, 16})),
    6: (4, frozenset({8, 16})),
}
PNG_MAX_DECOMPRESSED_BYTES = 64 * 1024 * 1024
_PNG_ADAM7_PASSES: tuple[tuple[int, int, int, int], ...] = (
    (0, 0, 8, 8),
    (4, 0, 8, 8),
    (0, 4, 4, 8),
    (2, 0, 4, 4),
    (0, 2, 2, 4),
    (1, 0, 2, 2),
    (0, 1, 1, 2),
)


CONTRACT_HEADING_RE = re.compile(r"^##\s+(C\d{2})\b", flags=re.MULTILINE)
ROADMAP_GATE_HEADING_RE = re.compile(r"^##\s+(G-[A-Z0-9-]+)\s*$", flags=re.MULTILINE)


def _find_duplicate_tokens(tokens: list[str]) -> list[str]:
    seen: set[str] = set()
    dups: list[str] = []
    for token in tokens:
        if token in seen and token not in dups:
            dups.append(token)
        seen.add(token)
    return dups


def parse_contract_ids(contracts_text: str) -> set[str]:
    return set(CONTRACT_HEADING_RE.findall(contracts_text))


def find_duplicate_contract_ids(contracts_text: str) -> list[str]:
    return _find_duplicate_tokens(CONTRACT_HEADING_RE.findall(contracts_text))


def parse_roadmap_gates(roadmap_text: str) -> set[str]:
    return set(ROADMAP_GATE_HEADING_RE.findall(roadmap_text))


def find_duplicate_roadmap_gates(roadmap_text: str) -> list[str]:
    return _find_duplicate_tokens(ROADMAP_GATE_HEADING_RE.findall(roadmap_text))


def parse_versioned_manifests_count(xtask_text: str) -> int:
    """Dynamically parse the VERSIONED_MANIFESTS / VERSIONED_MANIFEST_REL_PATHS count."""
    match = re.search(
        r"const\s+VERSIONED_MANIFESTS\s*:\s*\[[^\]]*;\s*(\d+)\s*\]\s*=\s*\[(.*?)\];",
        xtask_text,
        flags=re.DOTALL,
    )
    if match:
        declared = int(match.group(1))
        body_no_comments = re.sub(r"//[^\r\n]*|/\*.*?\*/", "", match.group(2), flags=re.DOTALL)
        entries = re.findall(r"ManifestKind::[A-Za-z0-9_]+", body_no_comments)
        if declared == 0 or len(entries) != declared:
            raise ValueError(
                f"VERSIONED_MANIFESTS declared length ({declared}) != entries ({len(entries)}) in {XTASK_MAIN_REL}."
            )
        return declared

    slice_match = re.search(
        r"const\s+VERSIONED_MANIFEST_REL_PATHS\s*:\s*&\[&str\]\s*=\s*&\[(.*?)\];",
        xtask_text,
        flags=re.DOTALL,
    )
    if slice_match:
        body_no_comments = re.sub(
            r"//[^\r\n]*|/\*.*?\*/", "", slice_match.group(1), flags=re.DOTALL
        )
        entries = re.findall(r'"[^"\r\n]+"', body_no_comments)
        if not entries:
            raise ValueError(
                f"VERSIONED_MANIFEST_REL_PATHS must contain at least one entry in {XTASK_MAIN_REL}."
            )
        return len(entries)

    raise ValueError(f"Could not locate `const VERSIONED_MANIFESTS` in {XTASK_MAIN_REL}.")


def parse_writestate_variants(plan_text: str) -> set[str]:
    match = re.search(
        r"pub enum WriteState\s*\{(.*?)\n\s*\}",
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


_TRANSITION_NODE_PAT = r"(?:\{[^}]+\}|[A-Z][A-Za-z0-9_]*(?:\s*\|\s*[A-Z][A-Za-z0-9_]*)*)"
TRANSITION_RE = re.compile(rf"({_TRANSITION_NODE_PAT})\s*(?:→|->)\s*(?=({_TRANSITION_NODE_PAT}))")
TRANSITION_RHS_ONLY_RE = re.compile(rf"(?:→|->)\s*({_TRANSITION_NODE_PAT})")
EXPLICIT_TRANSITION_RE = re.compile(r"\bTransition\s*:")
TRANSITION_RHS_CHECK_RE = re.compile(r"(?:→|->)\s*[*`]*(?:[A-Z][A-Za-z0-9_]*|\{)")
PARENTHETICAL_RE = re.compile(r"\([^()]*\)")
GATE_ID_RE = re.compile(r"\bG-[A-Z0-9-]+\b")


def check_transition_closure(plan_text: str, declared_writestate: set[str]) -> list[str]:
    """Verify that explicit state transition lines never reference undeclared states."""
    errors: list[str] = []
    allowed_states = declared_writestate | DECLARED_AUX_STATES
    writestate_re = (
        re.compile(r"\b(?:" + "|".join(re.escape(v) for v in sorted(declared_writestate)) + r")\b")
        if declared_writestate
        else None
    )

    for lineno, raw_line in enumerate(plan_text.splitlines(), start=1):
        line = raw_line.strip()
        if "→" not in line and "->" not in line:
            continue

        cleaned_paren = line
        while True:
            next_paren = PARENTHETICAL_RE.sub(" ", cleaned_paren)
            if next_paren == cleaned_paren:
                break
            cleaned_paren = next_paren
        cleaned = cleaned_paren.replace("`", "").replace("*", "")
        is_explicit_transition = EXPLICIT_TRANSITION_RE.search(cleaned) is not None
        if not is_explicit_transition:
            if writestate_re is None or not (
                writestate_re.search(line) is not None
                and TRANSITION_RHS_CHECK_RE.search(cleaned_paren) is not None
            ):
                continue

        seen_bad_states: set[str] = set()

        def _validate_raw_side(raw_side: str) -> None:
            if raw_side.startswith("{") and raw_side.endswith("}"):
                tokens = [tok.strip() for tok in raw_side[1:-1].split(",") if tok.strip()]
            else:
                tokens = [tok.strip() for tok in raw_side.split("|") if tok.strip()]
            for state in tokens:
                if state not in allowed_states and state not in seen_bad_states:
                    seen_bad_states.add(state)
                    errors.append(
                        f"Undeclared state `{state}` referenced in transition at line {lineno}: {line}"
                    )

        for m in TRANSITION_RE.finditer(cleaned):
            _validate_raw_side(m.group(1))
            _validate_raw_side(m.group(2))

        for m in TRANSITION_RHS_ONLY_RE.finditer(cleaned):
            _validate_raw_side(m.group(1))

    return errors


def check_dod_arithmetic(plan_text: str) -> list[str]:
    errors: list[str] = []
    s51_headings = re.findall(r"^### 5\.1\.", plan_text, flags=re.MULTILINE)
    if len(s51_headings) > 1:
        errors.append(
            f"Duplicate §5.1 heading detected in Master Plan (found {len(s51_headings)}, expected 1)."
        )
    s511_headings = re.findall(r"^#### 5\.1\.1\.", plan_text, flags=re.MULTILINE)
    if len(s511_headings) > 1:
        errors.append(
            f"Duplicate §5.1.1 heading detected in Master Plan (found {len(s511_headings)}, expected 1)."
        )
    heading = re.search(r"^### 5\.1\..*?\((\d+) пунктов", plan_text, flags=re.MULTILINE)
    declared_total: int | None = None
    if not heading:
        errors.append("Missing §5.1 DoD total count in heading.")
    else:
        declared_total = int(heading.group(1))

    s51_match = re.search(
        r"^### 5\.1\..*?\n(.*?)\n#### 5\.1\.1\.",
        plan_text,
        flags=re.DOTALL | re.MULTILINE,
    )
    if not s51_match:
        errors.append("Missing §5.1 body before §5.1.1.")
    else:
        s51_body = s51_match.group(1)
        group_counts = [
            int(m.group(1))
            for m in re.finditer(r"^\d+\.\s+\*\*[^*]+\((\d+)\):\*\*", s51_body, flags=re.MULTILINE)
        ]
        if not group_counts:
            errors.append("No numbered DoD groups found in §5.1.")
        elif declared_total is not None and sum(group_counts) != declared_total:
            errors.append(
                f"§5.1 DoD sum mismatch: declared {declared_total}, sum of groups {group_counts} = {sum(group_counts)}."
            )

    for phrase in FORBIDDEN_CONTRADICTION_PHRASES:
        if phrase in plan_text:
            errors.append(
                f"Forbidden contradictory phrase detected in Master Plan (`{phrase}`)."
            )

    s511_match = re.search(
        r"^#### 5\.1\.1\..*?(?=\n#{2,4}\s|\Z)",
        plan_text,
        flags=re.DOTALL | re.MULTILINE,
    )
    if not s511_match or re.search(r"\bBLOCKED\b", s511_match.group(0)) is None:
        errors.append("Master Plan missing mandatory `BLOCKED` gate policy (A01-01).")

    return errors


def check_traceability_graph(
    toml_data: dict,
    valid_contracts: set[str],
    valid_gates: set[str],
) -> list[str]:
    """Validate 75 locked requirement IDs, contract/gate/dependency refs, DAG, and release order."""
    errors: list[str] = []
    reqs = toml_data.get("requirement")
    if not isinstance(reqs, list):
        return [f"{TRACEABILITY_REL}: `requirement` must be a list of tables."]

    by_id: dict[str, dict] = {}
    for idx, req in enumerate(reqs, start=1):
        if not isinstance(req, dict):
            errors.append(f"{TRACEABILITY_REL}: requirement #{idx} is not a table.")
            continue
        req_id = req.get("id")
        if not isinstance(req_id, str) or not req_id.strip():
            errors.append(f"{TRACEABILITY_REL}: requirement #{idx} missing string `id`.")
            continue
        if req_id in by_id:
            errors.append(f"{TRACEABILITY_REL}: duplicate requirement id `{req_id}`.")
            continue
        by_id[req_id] = req

    # 1. Preserve all 75 approved mandatory requirement IDs
    missing_approved = sorted(APPROVED_REQUIREMENT_IDS - set(by_id.keys()))
    if missing_approved:
        errors.append(
            f"{TRACEABILITY_REL}: mandatory approved requirement ID(s) removed: {', '.join(missing_approved)}"
        )

    # 2. Check fields, enums, contract refs, gate refs, dependency existence & cross-release ordering
    for req_id, req in by_id.items():
        release = req.get("release")
        if not isinstance(release, str) or release not in RELEASE_ORDER:
            errors.append(f"{TRACEABILITY_REL}: `{req_id}` has unsupported release `{release}`.")

        status = req.get("status")
        if not isinstance(status, str) or status not in ALLOWED_REQUIREMENT_STATUSES:
            errors.append(
                f"{TRACEABILITY_REL}: `{req_id}` has invalid `status` `{status}` "
                f"(allowed: {sorted(ALLOWED_REQUIREMENT_STATUSES)})."
            )

        ev_status = req.get("evidence_status")
        if not isinstance(ev_status, str) or ev_status not in ALLOWED_EVIDENCE_STATUSES:
            errors.append(
                f"{TRACEABILITY_REL}: `{req_id}` has invalid `evidence_status` `{ev_status}` "
                f"(allowed: {sorted(ALLOWED_EVIDENCE_STATUSES)})."
            )

        gate = req.get("gate")
        if not isinstance(gate, str) or not gate or gate not in valid_gates:
            errors.append(
                f"{TRACEABILITY_REL}: `{req_id}` references unknown gate `{gate}` (not in {ROADMAP_REL})."
            )

        invariants = req.get("invariants")
        if not isinstance(invariants, list) or not invariants:
            errors.append(f"{TRACEABILITY_REL}: `{req_id}` missing non-empty `invariants`.")
        else:
            for inv in invariants:
                if not isinstance(inv, str) or inv not in valid_contracts:
                    errors.append(
                        f"{TRACEABILITY_REL}: `{req_id}` references unknown contract `{inv}` (not in {CONTRACTS_REL})."
                    )

        acceptance_tests = req.get("acceptance_tests")
        if (
            not isinstance(acceptance_tests, list)
            or not acceptance_tests
            or not all(isinstance(t, str) and t.strip() for t in acceptance_tests)
        ):
            errors.append(
                f"{TRACEABILITY_REL}: `{req_id}` `acceptance_tests` must be a non-empty list of non-empty strings."
            )

        deps = req.get("dependencies", [])
        if not isinstance(deps, list):
            errors.append(f"{TRACEABILITY_REL}: `{req_id}` `dependencies` must be a list.")
            continue
        for dep in deps:
            if not isinstance(dep, str) or dep not in by_id:
                errors.append(
                    f"{TRACEABILITY_REL}: `{req_id}` depends on unknown requirement `{dep}`."
                )
            else:
                dep_release = by_id[dep].get("release")
                if (
                    isinstance(release, str)
                    and release in RELEASE_ORDER
                    and isinstance(dep_release, str)
                    and dep_release in RELEASE_ORDER
                    and RELEASE_ORDER[dep_release] > RELEASE_ORDER[release]
                ):
                    errors.append(
                        f"{TRACEABILITY_REL}: invalid cross-release dependency `{req_id}` ({release}) -> `{dep}` ({dep_release})."
                    )

    # 3. Check DAG (zero dependency cycles)
    WHITE, GRAY, BLACK = 0, 1, 2
    color = {rid: WHITE for rid in by_id}

    def dfs(node: str, stack: list[str]) -> None:
        color[node] = GRAY
        deps = by_id[node].get("dependencies", [])
        if not isinstance(deps, list):
            color[node] = BLACK
            return
        for dep in deps:
            if not isinstance(dep, str) or dep not in by_id:
                continue
            if color[dep] == GRAY:
                cycle = " -> ".join(stack[stack.index(dep) :] + [dep])
                errors.append(f"{TRACEABILITY_REL}: dependency cycle detected: {cycle}")
            elif color[dep] == WHITE:
                dfs(dep, stack + [dep])
        color[node] = BLACK

    for rid in sorted(by_id.keys()):
        if color[rid] == WHITE:
            dfs(rid, [rid])

    return errors


def _check_gate_references_text(doc_text: str, valid_gates: set[str], label: str) -> list[str]:
    """Verify every G-* gate ID mentioned in document text exists in FINAL_ROADMAP.md."""
    errors: list[str] = []
    found = sorted(set(GATE_ID_RE.findall(doc_text)))
    unknown = [g for g in found if g not in valid_gates]
    if unknown:
        errors.append(
            f"{label}: references undefined gate ID(s) not present in {ROADMAP_REL}: {', '.join(unknown)}"
        )
    return errors



EVIDENCE_SCHEMA_VERSION = 3
EVIDENCE_SIGNING_DOMAIN = "UCC-RELEASE-EVIDENCE-V3"
EVIDENCE_SIGNATURE_ALGORITHM = "hybrid-ed25519-ml-dsa-87"
TRUST_ANCHORS_REL = "evidence/trust_anchors.json"
CANDIDATE_MANIFEST_SCHEMA_VERSION = 1
CANDIDATE_MANIFEST_SCHEMA_REL = "evidence/candidate_manifest.schema.json"
SUITE_REPORT_SCHEMA_VERSION = 1
CANDIDATE_ARTIFACT_KINDS: frozenset[str] = frozenset({"package", "driver", "tarball", "binary", "report"})
PROMOTED_PAYLOAD_KINDS: frozenset[str] = frozenset({"package", "driver", "tarball", "binary"})
DEFAULT_RELEASE_SUITE_POLICY: dict[str, dict] = {
    "design": {
        "mandatory_suites": [
            "workspace-release-tests",
            "sim-mode-a-tests",
            "uwcc-kernel-no-std-tests",
            "offline-tarball-smoke",
        ],
        "allowed_skips": {
            "workspace-release-tests": {
                "max_skipped": 2,
                "allowed_reason_prefixes": [
                    "ignored: ha08_reproducible_core_benchmarks",
                    "ignored: ha_plus_06_long_running_soak_rss_and_thread_stability",
                ],
            },
        },
    },
    "rc-gate": {
        "mandatory_suites": [
            "workspace-release-tests",
            "sim-mode-a-tests",
            "uwcc-kernel-no-std-tests",
            "offline-tarball-smoke",
        ],
        "allowed_skips": {
            "workspace-release-tests": {
                "max_skipped": 2,
                "allowed_reason_prefixes": [
                    "ignored: ha08_reproducible_core_benchmarks",
                    "ignored: ha_plus_06_long_running_soak_rss_and_thread_stability",
                ],
            },
        },
    },
    "release-gate": {
        "mandatory_suites": [
            "workspace-release-tests",
            "sim-mode-a-tests",
            "uwcc-kernel-no-std-tests",
            "offline-tarball-smoke",
        ],
        "allowed_skips": {
            "workspace-release-tests": {
                "max_skipped": 2,
                "allowed_reason_prefixes": [
                    "ignored: ha08_reproducible_core_benchmarks",
                    "ignored: ha_plus_06_long_running_soak_rss_and_thread_stability",
                ],
            },
        },
    },
}
_CANDIDATE_MANIFEST_ALLOWED_KEYS: frozenset[str] = frozenset(
    {
        "schema_version",
        "release_version",
        "source_tree_sha",
        "target_triple",
        "features",
        "toolchain",
        "artifacts",
        "required_suites",
        "suite_report_path",
        "reused_components",
        "evidence_refs",
    }
)
_CANDIDATE_ARTIFACT_ALLOWED_KEYS: frozenset[str] = frozenset(
    {"name", "kind", "target", "sha256", "path"}
)
_CANDIDATE_SUITE_ALLOWED_KEYS: frozenset[str] = frozenset(
    {"suite", "executable", "runner", "passed", "failed", "skipped", "skip_reasons"}
)
_CANDIDATE_REUSED_ALLOWED_KEYS: frozenset[str] = frozenset(
    {"component_id", "source_tree_sha", "component_digest", "equivalence_basis", "evidence_ref"}
)
HEX_40_RE = re.compile(r"\A[0-9a-f]{40}\Z")
HEX_64_RE = re.compile(r"\A[0-9a-f]{64}\Z")
HEX_128_RE = re.compile(r"\A[0-9a-f]{128}\Z")
HEX_5184_RE = re.compile(r"\A[0-9a-f]{5184}\Z")
HEX_9254_RE = re.compile(r"\A[0-9a-f]{9254}\Z")
PLACEHOLDER_TOKEN_RE = re.compile(r"(?i)(?:\b(?:todo|tbd|fake|dummy|placeholder)\b|(?<![a-z0-9])n/a(?![a-z0-9]))")


def _lp_bytes(data: bytes) -> bytes:
    return len(data).to_bytes(8, "big") + data


def compute_hybrid_key_fingerprint(ed25519_pk_hex: str, ml_dsa_87_pk_hex: str) -> str:
    """Compute RFC §2.2 composite key fingerprint: SHA-256(lp('ed25519')||pk_ed||lp('ml-dsa-87')||pk_ml)."""
    payload = (
        _lp_bytes(b"ed25519")
        + bytes.fromhex(ed25519_pk_hex)
        + _lp_bytes(b"ml-dsa-87")
        + bytes.fromhex(ml_dsa_87_pk_hex)
    )
    return hashlib.sha256(payload).hexdigest()


MAX_ARCH_TEXT_READ_BYTES = 32 * 1024 * 1024


def _containing_root(path: Path, *candidates: Path | None) -> Path | None:
    """Return the first resolved candidate root that contains `path`, or None."""
    for cand in candidates:
        if cand is None:
            continue
        try:
            rc = cand.resolve()
            rel = path.relative_to(rc)
            if ".." in rel.parts:
                continue
            return rc
        except (ValueError, OSError):
            continue
    return None


def _open_file_nofollow(
    path: Path,
    *,
    root: Path | None = None,
    disallow_symlink: bool = True,
) -> int:
    """Open a file read-only with O_BINARY | O_NONBLOCK and optional dir_fd O_DIRECTORY | O_NOFOLLOW traversal."""
    flags = (
        os.O_RDONLY
        | getattr(os, "O_NONBLOCK", 0)
        | getattr(os, "O_BINARY", 0)
    )
    o_dir = getattr(os, "O_DIRECTORY", 0)
    o_nofollow = getattr(os, "O_NOFOLLOW", 0)
    if disallow_symlink:
        flags |= o_nofollow
        if o_nofollow == 0 and path.is_symlink():
            raise OSError(errno.ELOOP, "refusing symlink", str(path))

    rel: Path | None = None
    if root is not None:
        try:
            rel = path.relative_to(root)
        except ValueError:
            raise OSError(
                errno.EXDEV,
                f"path {path} is not relative to root {root}",
                str(path),
            )
        if ".." in rel.parts:
            raise OSError(
                errno.EXDEV,
                f"path {path} contains parent traversal relative to root {root}",
                str(path),
            )

    can_dir_fd = (
        disallow_symlink
        and o_dir != 0
        and o_nofollow != 0
        and (os.open in getattr(os, "supports_dir_fd", set()))
    )
    if root is not None and rel is not None and rel.parts:
        if can_dir_fd:
            cur_fd = os.open(str(root), os.O_RDONLY | o_dir)
            try:
                for part in rel.parts[:-1]:
                    next_fd = os.open(part, os.O_RDONLY | o_dir | o_nofollow, dir_fd=cur_fd)
                    os.close(cur_fd)
                    cur_fd = next_fd
                return os.open(rel.parts[-1], flags, dir_fd=cur_fd)
            finally:
                os.close(cur_fd)
        if disallow_symlink:
            cur = root
            for part in rel.parts:
                cur = cur / part
                if cur.is_symlink():
                    raise OSError(errno.ELOOP, "refusing symlink", str(cur))
    elif disallow_symlink and path.parts:
        base = Path(path.anchor) if path.is_absolute() else Path(".")
        walk_parts = path.parts[1:] if path.is_absolute() else path.parts
        if ".." in walk_parts:
            raise OSError(
                errno.EXDEV,
                f"path {path} contains parent traversal without root",
                str(path),
            )
        if walk_parts:
            if can_dir_fd:
                cur_fd = os.open(str(base), os.O_RDONLY | o_dir)
                try:
                    for part in walk_parts[:-1]:
                        next_fd = os.open(part, os.O_RDONLY | o_dir | o_nofollow, dir_fd=cur_fd)
                        os.close(cur_fd)
                        cur_fd = next_fd
                    return os.open(walk_parts[-1], flags, dir_fd=cur_fd)
                finally:
                    os.close(cur_fd)
            cur = base
            for part in walk_parts:
                cur = cur / part
                if cur.is_symlink():
                    raise OSError(errno.ELOOP, "refusing symlink", str(cur))
    return os.open(str(path), flags)


def _sha256_regular_file_nofollow(path: Path, *, root: Path | None = None) -> str:
    """Hash a regular file using O_BINARY | O_NONBLOCK | O_NOFOLLOW + fstat(S_ISREG)."""
    fd = _open_file_nofollow(path, root=root, disallow_symlink=True)
    fd_owned = True
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise OSError(errno.EINVAL, "not a regular file", str(path))
        fh = os.fdopen(fd, "rb")
        fd_owned = False
        with fh:
            return hashlib.file_digest(fh, "sha256").hexdigest()
    finally:
        if fd_owned:
            os.close(fd)


def _read_text_bounded(
    path: Path,
    *,
    max_bytes: int = MAX_ARCH_TEXT_READ_BYTES,
    disallow_symlink: bool = False,
    root: Path | None = None,
) -> str:
    """Read a UTF-8 regular file with a strict byte bound and optional O_NOFOLLOW."""
    fd = _open_file_nofollow(path, root=root, disallow_symlink=disallow_symlink)
    fd_owned = True
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise OSError(f"expected regular file: {path}")
        if st.st_size > max_bytes:
            raise OSError(f"file exceeds {max_bytes}-byte safety bound: {path}")
        fh = os.fdopen(fd, "rb")
        fd_owned = False
        with fh:
            raw = fh.read(max_bytes + 1)
    finally:
        if fd_owned:
            try:
                os.close(fd)
            except OSError:
                pass
    if len(raw) > max_bytes:
        raise OSError(f"file exceeds {max_bytes}-byte safety bound: {path}")
    return raw.decode("utf-8")


def canonical_evidence_payload(record: dict) -> bytes:
    """Build deterministic length-prefixed canonical payload covered by hybrid ML-DSA-87 + Ed25519 signatures."""
    parts = [
        _lp_bytes(EVIDENCE_SIGNING_DOMAIN.encode("utf-8")),
        int(record["schema_version"]).to_bytes(4, "big"),
        _lp_bytes(str(record["signature_algorithm"]).encode("utf-8")),
        _lp_bytes(str(record["requirement_id"]).encode("utf-8")),
        _lp_bytes(str(record["target_release"]).encode("utf-8")),
        _lp_bytes(str(record["workflow"]).encode("utf-8")),
        _lp_bytes(str(record["status"]).encode("utf-8")),
        _lp_bytes(str(record["release_revision"]).encode("utf-8")),
        _lp_bytes(str(record["artifact_path"]).encode("utf-8")),
        _lp_bytes(str(record["artifact_sha256"]).encode("utf-8")),
        _lp_bytes(str(record["signer_key_id"]).encode("utf-8")),
    ]
    if record.get("tested_source_tree_sha") is not None:
        parts.append(_lp_bytes(b"tested_source_tree_sha"))
        parts.append(_lp_bytes(str(record["tested_source_tree_sha"]).encode("utf-8")))
    if record.get("target_triple") is not None:
        parts.append(_lp_bytes(b"target_triple"))
        parts.append(_lp_bytes(str(record["target_triple"]).encode("utf-8")))
    if record.get("component_digest") is not None:
        parts.append(_lp_bytes(b"component_digest"))
        parts.append(_lp_bytes(str(record["component_digest"]).encode("utf-8")))
    if record.get("tested_subject_sha256") is not None:
        parts.append(_lp_bytes(b"tested_subject_sha256"))
        parts.append(_lp_bytes(str(record["tested_subject_sha256"]).encode("utf-8")))
    if record.get("subject_digests") is not None:
        parts.append(_lp_bytes(b"subject_digests"))
        sd_val = record["subject_digests"]
        if isinstance(sd_val, list):
            parts.append(_lp_bytes(b"list"))
            parts.append(len(sd_val).to_bytes(8, "big"))
            for item in sorted(str(x) for x in sd_val):
                parts.append(_lp_bytes(item.encode("utf-8")))
        elif isinstance(sd_val, dict):
            parts.append(_lp_bytes(b"dict"))
            parts.append(len(sd_val).to_bytes(8, "big"))
            for k in sorted(str(x) for x in sd_val.keys()):
                parts.append(_lp_bytes(k.encode("utf-8")))
                parts.append(_lp_bytes(str(sd_val[k]).encode("utf-8")))
        else:
            parts.append(_lp_bytes(b"other"))
            parts.append(_lp_bytes(repr(sd_val).encode("utf-8")))
    return b"".join(parts)


def _is_executable_file(path: Path) -> bool:
    return not path.is_symlink() and path.is_file() and (os.name == "nt" or os.access(path, os.X_OK))


def _resolve_pqc_verifier_cmd(repo_root: Path | None, pqc_verifier_bin: Path | None) -> list[str] | None:
    if pqc_verifier_bin is not None:
        return [str(pqc_verifier_bin)] if _is_executable_file(pqc_verifier_bin) else None
    env_bin = os.environ.get("UCC_E6_VERIFY_BIN", "").strip()
    if env_bin:
        cand = Path(env_bin)
        if _is_executable_file(cand):
            return [str(cand)]
        if not cand.is_absolute() and repo_root is not None:
            rel_cand = repo_root / cand
            if _is_executable_file(rel_cand):
                return [str(rel_cand)]
        return None
    if repo_root is not None:
        ext = ".exe" if os.name == "nt" else ""
        for rel in (
            f"tools/target/sim-mode-a/ucc-e6-verify{ext}",
            f"tools/target/release/ucc-e6-verify{ext}",
            f"tools/target/debug/ucc-e6-verify{ext}",
            f"target/release/ucc-e6-verify{ext}",
            f"target/debug/ucc-e6-verify{ext}",
        ):
            cand = repo_root / rel
            if _is_executable_file(cand):
                return [str(cand)]
        tools_manifest = repo_root / "tools" / "Cargo.toml"
        if tools_manifest.is_file():
            return [
                "cargo",
                "run",
                "--quiet",
                "--manifest-path",
                str(tools_manifest),
                "--bin",
                "ucc-e6-verify",
                "--locked",
                "--offline",
                "--",
            ]
    return None


def _verify_hybrid_pqc_signature_detailed(
    ed25519_public_key_hex: str,
    ml_dsa_87_public_key_hex: str,
    payload: bytes,
    ed25519_signature_hex: str,
    ml_dsa_87_signature_hex: str,
    *,
    repo_root: Path | None = None,
    pqc_verifier_bin: Path | None = None,
) -> tuple[bool, str | None]:
    """Verify BOTH Ed25519 (RFC 8032 strict) and ML-DSA-87 (FIPS 204, ctx=b'') via `ucc-e6-verify` (fail-closed)."""
    if (
        not HEX_64_RE.match(ed25519_public_key_hex)
        or not HEX_5184_RE.match(ml_dsa_87_public_key_hex)
        or not HEX_128_RE.match(ed25519_signature_hex)
        or not HEX_9254_RE.match(ml_dsa_87_signature_hex)
    ):
        return False, "invalid hex length for hybrid public key or signature"
    base_cmd = _resolve_pqc_verifier_cmd(repo_root, pqc_verifier_bin)
    if base_cmd is None:
        return False, "pqc verifier binary `ucc-e6-verify` not found (set UCC_E6_VERIFY_BIN or --pqc-verifier)"
    cmd = base_cmd + [
        "verify-hybrid",
        "--ed25519-pk",
        ed25519_public_key_hex,
        "--mldsa87-pk",
        ml_dsa_87_public_key_hex,
        "--ed25519-sig",
        ed25519_signature_hex,
        "--mldsa87-sig",
        ml_dsa_87_signature_hex,
    ]
    try:
        proc = subprocess.run(cmd, input=payload, capture_output=True, check=False, timeout=60)
    except subprocess.TimeoutExpired as exc:
        return False, f"pqc verifier timed out after {exc.timeout}s ({cmd[0]})"
    except (OSError, subprocess.SubprocessError) as exc:
        return False, f"pqc verifier execution error ({cmd[0]}): {exc}"
    if proc.returncode == 0:
        return True, None
    stderr_lines = proc.stderr.decode("utf-8", errors="replace").strip().splitlines()
    detail = stderr_lines[-1] if stderr_lines else f"exit code {proc.returncode}"
    return False, f"pqc verifier rejected signature ({detail})"


def verify_hybrid_pqc_signature(
    ed25519_public_key_hex: str,
    ml_dsa_87_public_key_hex: str,
    payload: bytes,
    ed25519_signature_hex: str,
    ml_dsa_87_signature_hex: str,
    *,
    repo_root: Path | None = None,
    pqc_verifier_bin: Path | None = None,
) -> bool:
    """Verify BOTH Ed25519 (RFC 8032 strict) and ML-DSA-87 (FIPS 204, ctx=b'') via `ucc-e6-verify` (fail-closed)."""
    ok, _ = _verify_hybrid_pqc_signature_detailed(
        ed25519_public_key_hex,
        ml_dsa_87_public_key_hex,
        payload,
        ed25519_signature_hex,
        ml_dsa_87_signature_hex,
        repo_root=repo_root,
        pqc_verifier_bin=pqc_verifier_bin,
    )
    return ok


def _resolve_external_trust_floor(
    min_trust_floor_epoch: int | None = None,
    trust_floor_file: Path | None = None,
    *,
    require_external_trust_floor: bool = False,
) -> tuple[int | None, list[str]]:
    """Resolve an out-of-band monotone trust floor epoch (UCC-20)."""
    errs: list[str] = []
    resolved_epochs: list[int] = []

    if min_trust_floor_epoch is not None:
        if type(min_trust_floor_epoch) is not int or min_trust_floor_epoch < 1:
            errs.append(
                f"external trust floor `min_trust_floor_epoch` must be an integer >= 1 (got `{min_trust_floor_epoch}`)."
            )
        else:
            resolved_epochs.append(min_trust_floor_epoch)
    env_ep = os.environ.get("UCC_MIN_TRUST_FLOOR_EPOCH", "").strip()
    if env_ep:
        try:
            parsed = int(env_ep, 10)
        except ValueError:
            errs.append(f"invalid `UCC_MIN_TRUST_FLOOR_EPOCH` env value `{env_ep}` (expected integer >= 1).")
        else:
            if parsed < 1:
                errs.append(f"invalid `UCC_MIN_TRUST_FLOOR_EPOCH` env value `{parsed}` (expected >= 1).")
            else:
                resolved_epochs.append(parsed)

    floor_files: list[Path] = []
    if trust_floor_file is not None:
        floor_files.append(trust_floor_file)
    env_file = os.environ.get("UCC_TRUST_FLOOR_FILE", "").strip()
    if env_file:
        env_path = Path(env_file)
        if env_path not in floor_files:
            floor_files.append(env_path)

    for eff_file in floor_files:
        try:
            raw_text = _read_text_bounded(eff_file, disallow_symlink=True).strip()
            if raw_text.startswith("{"):
                obj = _loads_strict_json(raw_text)
                val = obj.get("trust_floor_epoch") if isinstance(obj, dict) else None
            else:
                val = int(raw_text, 10)
        except FileNotFoundError:
            errs.append(f"external trust floor file not found: `{eff_file}`.")
        except Exception as exc:
            errs.append(f"invalid external trust floor file `{eff_file}`: {exc}.")
        else:
            if type(val) is not int or val < 1:
                errs.append(
                    f"external trust floor file `{eff_file}` missing valid integer `trust_floor_epoch` >= 1 (got `{val}`)."
                )
            else:
                resolved_epochs.append(val)

    if errs:
        return None, errs
    if not resolved_epochs:
        if require_external_trust_floor:
            return None, [
                "external monotone trust floor is required (`--min-trust-floor-epoch`, `--trust-floor-file`, "
                "`UCC_MIN_TRUST_FLOOR_EPOCH`, or `UCC_TRUST_FLOOR_FILE`) — refusing to trust checkout-only epoch."
            ]
        return None, []
    return max(resolved_epochs), []


def _has_external_trust_floor_config(
    min_trust_floor_epoch: int | None = None,
    trust_floor_file: Path | None = None,
    *,
    require_external_trust_floor: bool = False,
) -> bool:
    return (
        min_trust_floor_epoch is not None
        or trust_floor_file is not None
        or require_external_trust_floor
        or bool(os.environ.get("UCC_MIN_TRUST_FLOOR_EPOCH", "").strip())
        or bool(os.environ.get("UCC_TRUST_FLOOR_FILE", "").strip())
    )


def _load_trust_anchors(
    path: Path,
    *,
    min_trust_floor_epoch: int | None = None,
    disallow_symlink: bool = False,
    root: Path | None = None,
) -> tuple[dict[str, dict], list[str]]:
    """Load composite public trust anchors (`ML-DSA-87 + Ed25519`, schema_version=3) for release evidence verification."""
    try:
        if root is not None:
            effective_root = _containing_root(path, root)
            if effective_root is None:
                return {}, [f"trust anchors path `{path}` escapes root `{root}`."]
        else:
            effective_root = None
        raw = _loads_strict_json(
            _read_text_bounded(path, disallow_symlink=disallow_symlink, root=effective_root)
        )
    except FileNotFoundError:
        return {}, [f"trust anchors file not found: `{path}`."]
    except Exception as exc:
        return {}, [f"invalid trust anchors JSON `{path}`: {exc}."]
    if not isinstance(raw, dict) or type(raw.get("schema_version")) is not int or raw.get("schema_version") != EVIDENCE_SCHEMA_VERSION:
        return {}, [
            f"unsupported trust anchors schema_version `{raw.get('schema_version') if isinstance(raw, dict) else None}` in `{path}` (expected {EVIDENCE_SCHEMA_VERSION}; legacy v1/v2 anchors rejected fail-closed)."
        ]
    registry_epoch = raw.get("registry_epoch")
    trust_floor_epoch = raw.get("trust_floor_epoch")
    top_errors: list[str] = []
    if type(registry_epoch) is not int or registry_epoch < 1:
        top_errors.append(
            f"trust anchors `{path}` missing valid integer `registry_epoch` >= 1 (got `{registry_epoch}`)."
        )
    if type(trust_floor_epoch) is not int or trust_floor_epoch < 1:
        top_errors.append(
            f"trust anchors `{path}` missing valid integer `trust_floor_epoch` >= 1 (got `{trust_floor_epoch}`)."
        )
    if not top_errors and registry_epoch < trust_floor_epoch:
        top_errors.append(
            f"trust anchors `{path}` rollback rejected: `registry_epoch` ({registry_epoch}) < `trust_floor_epoch` ({trust_floor_epoch})."
        )
    if not top_errors and min_trust_floor_epoch is not None:
        if type(min_trust_floor_epoch) is not int or min_trust_floor_epoch < 1:
            top_errors.append(
                f"invalid external `min_trust_floor_epoch` ({min_trust_floor_epoch}); expected integer >= 1."
            )
        else:
            if registry_epoch < min_trust_floor_epoch:
                top_errors.append(
                    f"trust anchors `{path}` external trust floor rollback rejected: "
                    f"`registry_epoch` ({registry_epoch}) < external `min_trust_floor_epoch` ({min_trust_floor_epoch})."
                )
            if trust_floor_epoch < min_trust_floor_epoch:
                top_errors.append(
                    f"trust anchors `{path}` external trust floor rollback rejected: "
                    f"`trust_floor_epoch` ({trust_floor_epoch}) < external `min_trust_floor_epoch` ({min_trust_floor_epoch})."
                )
    if top_errors:
        return {}, top_errors
    effective_epoch = max(registry_epoch, min_trust_floor_epoch) if min_trust_floor_epoch is not None else registry_epoch

    signers_list = raw.get("signers")
    if not isinstance(signers_list, list) or not signers_list:
        return {}, [f"trust anchors `{path}` must contain a non-empty `signers` list."]
    anchors: dict[str, dict] = {}
    errors: list[str] = []
    for idx, entry in enumerate(signers_list):
        if not isinstance(entry, dict):
            errors.append(f"trust anchors `{path}` entry #{idx} must be an object.")
            continue
        key_id = entry.get("key_id")
        ed_pub_hex = entry.get("ed25519_public_key_hex")
        ml_pub_hex = entry.get("ml_dsa_87_public_key_hex")
        fp_hex = entry.get("key_fingerprint_sha256")
        alg = entry.get("algorithm")
        status = entry.get("status")
        if not isinstance(key_id, str) or not key_id.strip():
            errors.append(f"trust anchors `{path}` entry #{idx} missing valid `key_id`.")
            continue
        if key_id in anchors:
            errors.append(f"trust anchors `{path}` duplicate `key_id`: `{key_id}`.")
            continue
        if (
            alg != EVIDENCE_SIGNATURE_ALGORITHM
            or not isinstance(ed_pub_hex, str)
            or not HEX_64_RE.match(ed_pub_hex)
            or not isinstance(ml_pub_hex, str)
            or not HEX_5184_RE.match(ml_pub_hex)
            or not isinstance(fp_hex, str)
            or not HEX_64_RE.match(fp_hex)
        ):
            errors.append(
                f"trust anchors `{path}` signer `{key_id}` has invalid `{EVIDENCE_SIGNATURE_ALGORITHM}` composite public key or fingerprint."
            )
            continue
        if compute_hybrid_key_fingerprint(ed_pub_hex, ml_pub_hex) != fp_hex:
            errors.append(
                f"trust anchors `{path}` signer `{key_id}` composite `key_fingerprint_sha256` mismatch."
            )
            continue
        if status not in ("active", "revoked"):
            errors.append(f"trust anchors `{path}` signer `{key_id}` has invalid status `{status}`.")
            continue
        created_at = entry.get("created_at_epoch")
        expires_at = entry.get("expires_at_epoch")
        if type(created_at) is not int or created_at < 1:
            errors.append(
                f"trust anchors `{path}` signer `{key_id}` missing valid integer `created_at_epoch` >= 1."
            )
            continue
        if type(expires_at) is not int or expires_at < 1:
            errors.append(
                f"trust anchors `{path}` signer `{key_id}` missing valid integer `expires_at_epoch` >= 1."
            )
            continue
        if created_at > expires_at:
            errors.append(
                f"trust anchors `{path}` signer `{key_id}` has `created_at_epoch` ({created_at}) > `expires_at_epoch` ({expires_at})."
            )
            continue
        if created_at > registry_epoch:
            errors.append(
                f"trust anchors `{path}` signer `{key_id}` has future `created_at_epoch` ({created_at}) > `registry_epoch` ({registry_epoch})."
            )
            continue
        if status == "revoked":
            revoked_at = entry.get("revoked_at_epoch")
            if type(revoked_at) is not int or revoked_at < created_at:
                errors.append(
                    f"trust anchors `{path}` revoked signer `{key_id}` missing valid integer `revoked_at_epoch` >= `created_at_epoch`."
                )
                continue
            if revoked_at > registry_epoch:
                errors.append(
                    f"trust anchors `{path}` revoked signer `{key_id}` has future `revoked_at_epoch` ({revoked_at}) > `registry_epoch` ({registry_epoch})."
                )
                continue
        elif effective_epoch > expires_at:
            errors.append(
                f"trust anchors `{path}` signer `{key_id}` is expired (`effective_epoch` {effective_epoch} > `expires_at_epoch` {expires_at})."
            )
            continue
        if "allowed_workflows" in entry and entry["allowed_workflows"] is not None:
            wfs = entry["allowed_workflows"]
            if not isinstance(wfs, list) or not all(isinstance(w, str) and w.strip() for w in wfs):
                errors.append(f"trust anchors `{path}` signer `{key_id}` has invalid `allowed_workflows`.")
                continue
        entry_copy = dict(entry)
        entry_copy["_registry_epoch"] = effective_epoch
        anchors[key_id] = entry_copy
    return anchors, errors


def _resolve_repo_relative_file(
    repo_root: Path,
    rel_path: str,
    *,
    allowed_subdir: str | None = None,
    disallow_symlink: bool = False,
) -> Path | None:
    if (
        not rel_path
        or "\x00" in rel_path
        or "\\" in rel_path
        or rel_path.startswith("/")
        or Path(rel_path).is_absolute()
        or ".." in Path(rel_path).parts
    ):
        return None
    try:
        root_resolved = repo_root.resolve()
        if disallow_symlink:
            cur = root_resolved
            for part in Path(rel_path).parts:
                cur = cur / part
                if cur.is_symlink():
                    return None
        candidate = (root_resolved / rel_path).resolve()
        candidate.relative_to(root_resolved)
        if allowed_subdir is not None:
            subdir_resolved = (root_resolved / allowed_subdir).resolve()
            subdir_resolved.relative_to(root_resolved)
            candidate.relative_to(subdir_resolved)
        if not candidate.is_file():
            return None
        return candidate
    except (ValueError, OSError):
        return None


def _resolve_in_repo_trust_anchors(repo_root: Path) -> Path | None:
    """Resolve in-repo `evidence/trust_anchors.json` strictly within `evidence/` without following symlinks."""
    return _resolve_repo_relative_file(
        repo_root,
        TRUST_ANCHORS_REL,
        allowed_subdir="evidence",
        disallow_symlink=True,
    )


def _reject_duplicate_json_keys(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    obj: dict[str, Any] = {}
    for key, val in pairs:
        if key in obj:
            raise json.JSONDecodeError(f"duplicate JSON object key: {key!r}", "", 0)
        obj[key] = val
    return obj


def _reject_json_constant(token: str) -> Any:
    raise json.JSONDecodeError(f"non-standard JSON constant is forbidden: {token!r}", "", 0)


def _loads_strict_json(text: str) -> Any:
    return json.loads(
        text,
        object_pairs_hook=_reject_duplicate_json_keys,
        parse_constant=_reject_json_constant,
    )


def _has_symlink_component(root: Path, norm_rel: str) -> bool:
    cur = root
    for part in norm_rel.split("/"):
        if not part:
            continue
        cur = cur / part
        try:
            if cur.is_symlink():
                return True
        except OSError:
            return True
    return False


def _resolve_evidence_file(
    repo_root: Path,
    evidence_rel: str,
    evidence_dir: Path | None = None,
) -> tuple[Path | None, bool]:
    """Resolve an `evidence/*.evidence.json` file from out-of-band `evidence_dir` (if given) or in-repo `evidence/`.

    Returns `(resolved_path, from_evidence_dir)`. Symlinks are always rejected fail-closed
    (never falling back from a symlinked OOB entry to a stale in-repo file).
    """
    norm_rel = _normalize_rel_path(evidence_rel)
    if norm_rel is None:
        return None, False
    if evidence_dir is not None:
        if not evidence_dir.is_dir() or evidence_dir.is_symlink():
            return None, True
        if _has_symlink_component(evidence_dir, norm_rel):
            return None, True
        oob = _resolve_repo_relative_file(
            evidence_dir, norm_rel, allowed_subdir="evidence", disallow_symlink=True
        )
        if oob is not None:
            return oob, True
        if os.path.lexists(evidence_dir / norm_rel):
            return None, True
        if norm_rel.startswith("evidence/"):
            stripped = norm_rel[len("evidence/") :]
            if _has_symlink_component(evidence_dir, stripped):
                return None, True
            oob_flat = _resolve_repo_relative_file(evidence_dir, stripped, disallow_symlink=True)
            if oob_flat is not None:
                return oob_flat, True
            if os.path.lexists(evidence_dir / stripped):
                return None, True
    in_repo = _resolve_repo_relative_file(
        repo_root, norm_rel, allowed_subdir="evidence", disallow_symlink=True
    )
    return in_repo, False


def _resolve_oob_artifact_candidates(evidence_dir: Path, norm_rel: str) -> tuple[Path | None, bool]:
    """Search `evidence_dir` for `norm_rel`, stripped `evidence/`, or flat `evidence/artifacts/<leaf>`.

    Returns `(resolved_path, symlink_rejected)`. If any candidate hits a symlink, returns `(None, True)`
    so callers fail closed instead of falling back to stale in-repo artifacts.
    """
    if not evidence_dir.is_dir() or evidence_dir.is_symlink():
        return None, True
    candidates: list[str] = [norm_rel]
    if norm_rel.startswith("evidence/"):
        candidates.append(norm_rel.removeprefix("evidence/"))
    if norm_rel.startswith("evidence/artifacts/"):
        art_leaf = norm_rel.removeprefix("evidence/artifacts/")
        if "/" not in art_leaf:
            candidates.append(art_leaf)
    for cand in candidates:
        if _has_symlink_component(evidence_dir, cand):
            return None, True
        resolved = _resolve_repo_relative_file(evidence_dir, cand, disallow_symlink=True)
        if resolved is not None:
            return resolved, False
        if os.path.lexists(evidence_dir / cand):
            return None, True
    return None, False


def _resolve_evidence_artifact_file(
    repo_root: Path,
    art_rel: str,
    *,
    evidence_dir: Path | None,
    from_evidence_dir: bool,
    artifacts_dir: Path | None = None,
    prefer_artifacts_dir: bool = False,
) -> Path | None:
    """Resolve an artifact referenced by a signed evidence record.

    When the evidence record came from out-of-band `evidence_dir`, check `evidence_dir`
    FIRST (trying normalized `art_rel`, `evidence/`-stripped, and flat `evidence/artifacts/<leaf>`,
    always failing closed on symlinks) so out-of-band artifacts take precedence over stale in-repo
    files. Otherwise (or if not found in `evidence_dir`), fall back to `artifacts_dir`
    and `repo_root` matching existing precedence and symlink checks.
    """
    norm_rel = _normalize_rel_path(art_rel)
    if norm_rel is None:
        return None
    if from_evidence_dir and evidence_dir is not None:
        oob, sym_rejected = _resolve_oob_artifact_candidates(evidence_dir, norm_rel)
        if sym_rejected:
            return None
        if oob is not None:
            return oob

    if prefer_artifacts_dir and artifacts_dir is not None:
        if artifacts_dir.is_symlink() or _has_symlink_component(artifacts_dir, norm_rel):
            return None
        art_path = _resolve_repo_relative_file(artifacts_dir, norm_rel, disallow_symlink=True)
        if art_path is not None:
            return art_path
        if os.path.lexists(artifacts_dir / norm_rel):
            return None
        if _has_symlink_component(repo_root, norm_rel):
            return None
        art_path = _resolve_repo_relative_file(repo_root, norm_rel, disallow_symlink=True)
        if art_path is not None:
            return art_path
        if os.path.lexists(repo_root / norm_rel):
            return None
    else:
        if _has_symlink_component(repo_root, norm_rel):
            return None
        art_path = _resolve_repo_relative_file(repo_root, norm_rel, disallow_symlink=True)
        if art_path is not None:
            return art_path
        if os.path.lexists(repo_root / norm_rel):
            return None
        if artifacts_dir is not None:
            if artifacts_dir.is_symlink() or _has_symlink_component(artifacts_dir, norm_rel):
                return None
            art_path = _resolve_repo_relative_file(artifacts_dir, norm_rel, disallow_symlink=True)
            if art_path is not None:
                return art_path
            if os.path.lexists(artifacts_dir / norm_rel):
                return None

    if not from_evidence_dir and evidence_dir is not None:
        oob, sym_rejected = _resolve_oob_artifact_candidates(evidence_dir, norm_rel)
        if sym_rejected:
            return None
        if oob is not None:
            return oob
    return None


def _normalize_rel_path(rel_path: str) -> str | None:
    """Normalize a repo/artifact-relative POSIX path, rejecting NUL, backslashes, absolute paths, and `..`."""
    if (
        not isinstance(rel_path, str)
        or not rel_path
        or "\x00" in rel_path
        or "\\" in rel_path
        or rel_path.startswith("/")
        or Path(rel_path).is_absolute()
        or ".." in PurePosixPath(rel_path).parts
    ):
        return None
    norm = posixpath.normpath(rel_path)
    if not norm or norm in (".", "..") or norm.startswith("/") or norm.startswith("../"):
        return None
    return norm


def _clean_git_env() -> dict[str, str]:
    """Return a copy of os.environ stripped of GIT_* overrides with isolated config."""
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    env["GIT_TERMINAL_PROMPT"] = "0"
    env["GIT_NO_REPLACE_OBJECTS"] = "1"
    return env


def _get_git_head_revision(repo_root: Path) -> str | None:
    """Return 40-hex `git rev-parse --verify HEAD` or None on error."""
    git_env = _clean_git_env()
    safe_dir = f"safe.directory={repo_root.resolve()}"
    try:
        proc = subprocess.run(
            ["git", "-c", safe_dir, "-C", str(repo_root), "rev-parse", "--verify", "HEAD"],
            capture_output=True,
            text=True,
            check=False,
            timeout=30,
            env=git_env,
        )
        head_sha = proc.stdout.strip()
        if proc.returncode == 0 and HEX_40_RE.match(head_sha):
            return head_sha
    except (OSError, subprocess.TimeoutExpired):
        return None
    return None


_GIT_HEAD_CACHE_KEY: object = object()


def _get_git_head_revision_cached(
    repo_root: Path, cache: dict[object, object]
) -> str | None:
    if _GIT_HEAD_CACHE_KEY not in cache:
        cache[_GIT_HEAD_CACHE_KEY] = _get_git_head_revision(repo_root)
    val = cache[_GIT_HEAD_CACHE_KEY]
    return val if isinstance(val, str) else None


def _verify_git_head_revision(repo_root: Path, revision: str, cache: dict[object, object]) -> bool:
    """Verify exact equality with `git rev-parse HEAD` (fail-closed; no silent ancestor fallback)."""
    if revision in cache:
        return bool(cache[revision])
    head_sha = _get_git_head_revision_cached(repo_root, cache)
    ok = head_sha is not None and revision == head_sha
    cache[revision] = ok
    return ok


def _verify_git_evidence_only_ancestor(
    repo_root: Path,
    ev_sha: str,
    target_rev: str,
    cache: dict[tuple[str, str], bool] | None = None,
) -> bool:
    """Allow in-repo evidence signed on an ancestor `ev_sha` of `target_rev` ONLY when
    `git diff --name-only <ev_sha>..<target_rev>` touches zero files outside `evidence/`
    and `docs/architecture/REQUIREMENTS_TRACEABILITY.toml` (fail-closed).
    """
    if not (isinstance(ev_sha, str) and HEX_40_RE.match(ev_sha)):
        return False
    if not (isinstance(target_rev, str) and HEX_40_RE.match(target_rev)):
        return False
    if ev_sha == target_rev:
        return True
    key = (ev_sha, target_rev)
    if cache is not None and key in cache:
        return cache[key]
    git_env = _clean_git_env()
    safe_dir = f"safe.directory={repo_root.resolve()}"
    ok = False
    try:
        anc = subprocess.run(
            [
                "git",
                "-c",
                safe_dir,
                "-C",
                str(repo_root),
                "merge-base",
                "--is-ancestor",
                ev_sha,
                target_rev,
            ],
            capture_output=True,
            text=True,
            check=False,
            timeout=30,
            env=git_env,
        )
        if anc.returncode == 0:
            diff_proc = subprocess.run(
                [
                    "git",
                    "-c",
                    safe_dir,
                    "-C",
                    str(repo_root),
                    "diff",
                    "--name-only",
                    "--no-renames",
                    "--ignore-submodules=none",
                    "--no-relative",
                    "-z",
                    f"{ev_sha}..{target_rev}",
                ],
                capture_output=True,
                check=False,
                timeout=30,
                env=git_env,
            )
            if diff_proc.returncode == 0:
                raw_out = diff_proc.stdout
                decoded = (
                    raw_out.decode("utf-8", errors="surrogateescape")
                    if isinstance(raw_out, bytes)
                    else raw_out
                )
                changed = [item for item in decoded.split("\x00") if item]
                ok = True
                for rel in changed:
                    if rel.startswith("/") or ".." in PurePosixPath(rel).parts:
                        ok = False
                        break
                    if not (rel.startswith("evidence/") or rel == TRACEABILITY_REL):
                        ok = False
                        break
    except (OSError, subprocess.TimeoutExpired, UnicodeDecodeError):
        ok = False
    if cache is not None:
        cache[key] = ok
    return ok


def _verify_signed_evidence_record(
    *,
    req_id: str,
    req_rank: int,
    target_release: str,
    target_rank: int,
    evidence_rel: str,
    repo_root: Path,
    anchors: dict[str, dict],
    expected_revision: str | None,
    has_git: bool,
    git_cache: dict[object, object],
    pqc_verifier_bin: Path | None = None,
    artifact_sha_cache: dict[Path, str] | None = None,
    verify_revision: bool = True,
    verify_signature: bool = True,
    prefix_label: str | None = None,
    evidence_dir: Path | None = None,
    git_ancestor_cache: dict[tuple[str, str], bool] | None = None,
) -> list[str]:
    label = prefix_label if prefix_label is not None else f"BLOCKED [{target_release}]"
    prefix = f"{label} `{req_id}` (`{evidence_rel}`)"
    ev_path, from_evidence_dir = _resolve_evidence_file(repo_root, evidence_rel, evidence_dir)
    if ev_path is None:
        return [f"{prefix}: evidence file does not resolve inside repo root `evidence/` (or is a symlink)."]
    try:
        rec = _loads_strict_json(_read_text_bounded(ev_path, disallow_symlink=True, root=_containing_root(ev_path, evidence_dir, repo_root)))
    except Exception as exc:
        return [f"{prefix}: invalid evidence JSON ({exc})."]
    if not isinstance(rec, dict):
        return [f"{prefix}: evidence record must be a JSON object."]

    errs: list[str] = []
    sv = rec.get("schema_version")
    if type(sv) is not int or sv != EVIDENCE_SCHEMA_VERSION:
        errs.append(
            f"{prefix}: unsupported schema_version `{sv}` (expected {EVIDENCE_SCHEMA_VERSION}; legacy v1/v2 downgrade rejected)."
        )
    if rec.get("requirement_id") != req_id:
        errs.append(f"{prefix}: requirement_id mismatch (`{rec.get('requirement_id')}` != `{req_id}`).")
    rec_rel = rec.get("target_release")
    if not isinstance(rec_rel, str) or rec_rel not in RELEASE_ORDER or not (req_rank <= RELEASE_ORDER[rec_rel] <= target_rank):
        errs.append(f"{prefix}: target_release `{rec_rel}` does not satisfy `{target_release}`.")
    workflow = rec.get("workflow")
    if not isinstance(workflow, str) or not workflow.strip():
        errs.append(f"{prefix}: missing producing `workflow`.")
    if rec.get("status") != "passed":
        errs.append(f"{prefix}: status is `{rec.get('status')}` (must be `passed`).")

    rev = rec.get("release_revision")
    if not isinstance(rev, str) or not HEX_40_RE.match(rev):
        errs.append(f"{prefix}: invalid 40-hex `release_revision`.")
        rev_valid = False
    else:
        rev_valid = True

    ev_sha: str | None = None
    ev_sha_field: str | None = None
    if "tested_source_tree_sha" in rec:
        tested_sha = rec.get("tested_source_tree_sha")
        if not isinstance(tested_sha, str) or not HEX_40_RE.match(tested_sha):
            errs.append(f"{prefix}: invalid 40-hex `tested_source_tree_sha`.")
        else:
            ev_sha = tested_sha
            ev_sha_field = "tested_source_tree_sha"
    elif rev_valid:
        ev_sha = rev
        ev_sha_field = "release_revision"

    if ev_sha is not None and ev_sha_field is not None and verify_revision:
        if expected_revision is not None:
            rev_ok = ev_sha == expected_revision or (
                not from_evidence_dir
                and has_git
                and _verify_git_evidence_only_ancestor(
                    repo_root, ev_sha, expected_revision, git_ancestor_cache
                )
            )
            if not rev_ok:
                errs.append(
                    f"{prefix}: {ev_sha_field} `{ev_sha}` != expected `{expected_revision}`."
                )
        elif has_git:
            rev_ok = _verify_git_head_revision(repo_root, ev_sha, git_cache)
            if not rev_ok and not from_evidence_dir:
                head_sha = _get_git_head_revision_cached(repo_root, git_cache)
                if head_sha is not None:
                    rev_ok = _verify_git_evidence_only_ancestor(
                        repo_root, ev_sha, head_sha, git_ancestor_cache
                    )
            if not rev_ok:
                errs.append(
                    f"{prefix}: {ev_sha_field} `{ev_sha}` != Git HEAD (exact HEAD or evidence-only ancestor required)."
                )
        else:
            errs.append(
                f"{prefix}: cannot verify `{ev_sha_field}` without a Git repository or `--expected-revision`."
            )

    art_rel = rec.get("artifact_path")
    art_sha = rec.get("artifact_sha256")
    if not isinstance(art_rel, str) or not isinstance(art_sha, str) or not HEX_64_RE.match(art_sha):
        errs.append(f"{prefix}: missing valid `artifact_path` / 64-hex `artifact_sha256`.")
    else:
        art_path = _resolve_evidence_artifact_file(
            repo_root,
            art_rel,
            evidence_dir=evidence_dir,
            from_evidence_dir=from_evidence_dir,
        )
        if art_path is None:
            errs.append(f"{prefix}: artifact `{art_rel}` does not resolve inside repo root.")
        else:
            try:
                if artifact_sha_cache is not None and art_path in artifact_sha_cache:
                    actual_sha = artifact_sha_cache[art_path]
                else:
                    actual_sha = _sha256_regular_file_nofollow(art_path, root=_containing_root(art_path, evidence_dir, repo_root))
                    if artifact_sha_cache is not None:
                        artifact_sha_cache[art_path] = actual_sha
            except OSError as exc:
                errs.append(f"{prefix}: unable to read artifact `{art_rel}` ({exc}).")
            else:
                if actual_sha != art_sha:
                    errs.append(
                        f"{prefix}: artifact SHA-256 mismatch for `{art_rel}` (declared `{art_sha}`, actual `{actual_sha}`)."
                    )

    signer_id = rec.get("signer_key_id")
    alg = rec.get("signature_algorithm")
    ed_sig_hex = rec.get("ed25519_signature_hex")
    ml_sig_hex = rec.get("ml_dsa_87_signature_hex")
    if (
        alg != EVIDENCE_SIGNATURE_ALGORITHM
        or not isinstance(ed_sig_hex, str)
        or not HEX_128_RE.match(ed_sig_hex)
        or not isinstance(ml_sig_hex, str)
        or not HEX_9254_RE.match(ml_sig_hex)
    ):
        errs.append(f"{prefix}: missing or invalid `{EVIDENCE_SIGNATURE_ALGORITHM}` hybrid signature.")
    elif not isinstance(signer_id, str) or signer_id not in anchors:
        errs.append(f"{prefix}: untrusted signer `{signer_id}`.")
    else:
        anchor = anchors[signer_id]
        if anchor.get("status") != "active":
            errs.append(f"{prefix}: signer `{signer_id}` is not active (status=`{anchor.get('status')}`).")
        else:
            reg_ep = anchor.get("_registry_epoch")
            exp_ep = anchor.get("expires_at_epoch")
            if type(reg_ep) is int and type(exp_ep) is int and reg_ep > exp_ep:
                errs.append(
                    f"{prefix}: signer `{signer_id}` is expired (`registry_epoch` {reg_ep} > `expires_at_epoch` {exp_ep})."
                )
        allowed_wfs = anchor.get("allowed_workflows")
        if allowed_wfs is not None and (not isinstance(allowed_wfs, list) or workflow not in allowed_wfs):
            errs.append(f"{prefix}: signer `{signer_id}` is not authorized for workflow `{workflow}`.")
        if verify_signature and not errs:
            payload = canonical_evidence_payload(rec)
            ok, verify_err = _verify_hybrid_pqc_signature_detailed(
                anchor["ed25519_public_key_hex"],
                anchor["ml_dsa_87_public_key_hex"],
                payload,
                ed_sig_hex,
                ml_sig_hex,
                repo_root=repo_root,
                pqc_verifier_bin=pqc_verifier_bin,
            )
            if not ok:
                suffix = f" ({verify_err})" if verify_err else ""
                errs.append(
                    f"{prefix}: hybrid ML-DSA-87 + Ed25519 signature verification failed for signer `{signer_id}`{suffix}."
                )
    return errs


def _is_fake_or_doc_only_evidence(item_stripped: str) -> bool:
    low = item_stripped.lower()
    if DOC_PATH_SUFFIX_RE.search(item_stripped):
        return True
    if PLACEHOLDER_TOKEN_RE.search(item_stripped):
        return True
    return any(marker in low for marker in FAKE_OR_DOC_ONLY_EVIDENCE_MARKERS)


def _extract_signed_evidence_rel(item_stripped: str) -> str | None:
    """Extract repo-relative `evidence/*.evidence.json` path from an evidence entry, or None if not a signed evidence ref."""
    if item_stripped.startswith("evidence:"):
        cand = item_stripped[len("evidence:") :].strip()
    else:
        cand = item_stripped
    if cand.startswith("evidence/") and cand.endswith(".evidence.json"):
        return cand
    return None


def check_release_evidence_gate(
    toml_data: dict,
    target_release: str,
    *,
    repo_root: Path | None = None,
    trust_anchors_path: Path | None = None,
    expected_revision: str | None = None,
    pqc_verifier_bin: Path | None = None,
    evidence_dir: Path | None = None,
    min_trust_floor_epoch: int | None = None,
    trust_floor_file: Path | None = None,
    require_external_trust_floor: bool = False,
) -> list[str]:
    """Real release promotion gate: enforces machine-verifiable hybrid ML-DSA-87 + Ed25519 (schema_version=3) signed evidence & artifact provenance."""
    if not isinstance(target_release, str) or target_release not in RELEASE_ORDER:
        return [f"Unsupported target release `{target_release}` (expected one of {sorted(RELEASE_ORDER)})."]

    target_rank = RELEASE_ORDER[target_release]
    errors: list[str] = []
    reqs = toml_data.get("requirement")
    if not isinstance(reqs, list) or not reqs:
        errors.append(
            f"BLOCKED [{target_release}]: `{TRACEABILITY_REL}` missing non-empty `requirement` list."
        )
        return errors

    anchors: dict[str, dict] = {}
    anchors_errors: list[str] = []
    anchors_loaded = False
    has_git = repo_root is not None and (repo_root / ".git").exists()
    git_cache: dict[object, object] = {}
    git_ancestor_cache: dict[tuple[str, str], bool] = {}
    artifact_sha_cache: dict[Path, str] = {}

    matched_reqs = 0
    for req in reqs:
        if not isinstance(req, dict):
            errors.append(
                f"BLOCKED [{target_release}]: invalid requirement entry (expected table)."
            )
            continue
        req_id = req.get("id")
        if not isinstance(req_id, str) or not req_id.strip():
            errors.append(
                f"BLOCKED [{target_release}]: requirement entry missing non-empty string `id`."
            )
            continue
        rel = req.get("release")
        if not isinstance(rel, str) or rel not in RELEASE_ORDER:
            errors.append(
                f"BLOCKED [{target_release}] `{req_id}`: unsupported release `{rel}`."
            )
            continue
        if RELEASE_ORDER[rel] > target_rank:
            continue
        req_rank = RELEASE_ORDER[rel]
        matched_reqs += 1

        status = req.get("status")
        ev_status = req.get("evidence_status")
        if status != "verified":
            errors.append(
                f"BLOCKED [{target_release}] `{req_id}`: status is `{status}` (must be `verified`)."
            )
        if ev_status != "verified":
            errors.append(
                f"BLOCKED [{target_release}] `{req_id}`: evidence_status is `{ev_status}` (must be `verified`)."
            )

        evidence = req.get("evidence")
        if not isinstance(evidence, list) or not evidence:
            errors.append(f"BLOCKED [{target_release}] `{req_id}`: missing evidence entries.")
            continue

        evidence_files: list[str] = []
        for item in evidence:
            if not isinstance(item, str) or not item.strip():
                errors.append(f"BLOCKED [{target_release}] `{req_id}`: empty evidence entry.")
                continue
            item_stripped = item.strip()
            if _is_fake_or_doc_only_evidence(item_stripped):
                errors.append(
                    f"BLOCKED [{target_release}] `{req_id}`: fake or doc-only evidence rejected (`{item}`)."
                )
                continue

            ev_rel = _extract_signed_evidence_rel(item_stripped)
            if ev_rel is not None:
                evidence_files.append(ev_rel)
            else:
                errors.append(
                    f"BLOCKED [{target_release}] `{req_id}`: unverified or non-signed evidence entry rejected (`{item}`)."
                )

        if not evidence_files:
            errors.append(
                f"BLOCKED [{target_release}] `{req_id}`: evidence lacks a resolvable signed `.evidence.json` record (bare SHA strings are rejected)."
            )
            continue

        if repo_root is None:
            errors.append(
                f"BLOCKED [{target_release}] `{req_id}`: `repo_root` is required to verify signed evidence artifacts."
            )
            continue

        if not anchors_loaded:
            anchors_loaded = True
            ext_floor, floor_errs = _resolve_external_trust_floor(
                min_trust_floor_epoch,
                trust_floor_file,
                require_external_trust_floor=require_external_trust_floor,
            )
            if floor_errs:
                anchors_errors = floor_errs
            elif trust_anchors_path is not None:
                anchors, anchors_errors = _load_trust_anchors(
                    trust_anchors_path,
                    min_trust_floor_epoch=ext_floor,
                    disallow_symlink=True,
                    root=trust_anchors_path.parent.resolve(),
                )
            else:
                resolved_ta = _resolve_in_repo_trust_anchors(repo_root)
                if resolved_ta is None:
                    anchors_errors = [
                        f"trust anchors file `{TRUST_ANCHORS_REL}` does not resolve inside repo root."
                    ]
                else:
                    anchors, anchors_errors = _load_trust_anchors(
                        resolved_ta,
                        min_trust_floor_epoch=ext_floor,
                        disallow_symlink=True,
                        root=repo_root,
                    )
            if anchors_errors:
                errors.extend(f"BLOCKED [{target_release}]: {e}" for e in anchors_errors)

        if anchors_errors:
            continue

        for ev_rel in evidence_files:
            ev_errs = _verify_signed_evidence_record(
                req_id=req_id,
                req_rank=req_rank,
                target_release=target_release,
                target_rank=target_rank,
                evidence_rel=ev_rel,
                repo_root=repo_root,
                anchors=anchors,
                expected_revision=expected_revision,
                has_git=has_git,
                git_cache=git_cache,
                pqc_verifier_bin=pqc_verifier_bin,
                artifact_sha_cache=artifact_sha_cache,
                evidence_dir=evidence_dir,
                git_ancestor_cache=git_ancestor_cache,
            )
            if ev_errs:
                errors.extend(ev_errs)

    if matched_reqs == 0:
        errors.append(
            f"BLOCKED [{target_release}]: zero requirements matched target release `{target_release}`."
        )

    return errors


def _governing_release_line(version: str) -> str | None:
    """Map a SemVer release or prerelease string to its governing release line in RELEASE_ORDER."""
    m = SEMVER_RELEASE_RE.match(version.strip())
    if not m:
        return None
    major = int(m.group("major"))
    minor = int(m.group("minor"))
    if major >= 2:
        return "2.0.0"
    if major == 1 and minor >= 3:
        return "1.3.0"
    if major == 1 and minor >= 2:
        return "1.2.0"
    return None


def _verify_candidate_evidence_ref(
    *,
    label: str,
    evidence_rel: str,
    repo_root: Path,
    artifacts_dir: Path | None,
    anchors: dict[str, dict],
    expected_release_version: str | None,
    expected_source_tree_sha: str | None,
    expected_target_triple: str | None,
    expected_component_digest: str | None = None,
    allow_earlier_release_line: bool = False,
    artifact_by_rel: dict[str, dict] | None = None,
    artifact_by_name: dict[str, dict] | None = None,
    verify_bin: Path | None = None,
    artifact_sha_cache: dict[Path, str] | None = None,
    evidence_dir: Path | None = None,
    has_git: bool | None = None,
    git_ancestor_cache: dict[tuple[str, str], bool] | None = None,
    attested_digests: set[str] | None = None,
) -> list[str]:
    """Verify a signed hybrid ML-DSA-87 + Ed25519 evidence record bound to a candidate manifest or reused component."""
    prefix = f"{label} (`{evidence_rel}`)"
    if (
        not isinstance(evidence_rel, str)
        or not evidence_rel.startswith("evidence/")
        or not evidence_rel.endswith(".evidence.json")
    ):
        return [f"{prefix}: evidence reference must be a relative `evidence/*.evidence.json` path."]
    ev_path, from_evidence_dir = _resolve_evidence_file(repo_root, evidence_rel, evidence_dir)
    if ev_path is None:
        return [f"{prefix}: evidence file does not exist, is a symlink, or escapes `evidence/`."]
    eff_has_git = has_git if has_git is not None else (repo_root / ".git").exists()
    try:
        rec = _loads_strict_json(_read_text_bounded(ev_path, disallow_symlink=True, root=_containing_root(ev_path, evidence_dir, repo_root)))
    except Exception as exc:
        return [f"{prefix}: invalid evidence JSON ({exc})."]
    if not isinstance(rec, dict):
        return [f"{prefix}: evidence record must be a JSON object."]

    errs: list[str] = []
    sv = rec.get("schema_version")
    if type(sv) is not int or sv != EVIDENCE_SCHEMA_VERSION:
        errs.append(
            f"{prefix}: unsupported schema_version `{sv}` (expected {EVIDENCE_SCHEMA_VERSION})."
        )
    req_id = rec.get("requirement_id")
    if not isinstance(req_id, str) or not req_id.strip():
        errs.append(f"{prefix}: missing non-empty `requirement_id`.")

    rec_rel = rec.get("target_release")
    if not isinstance(rec_rel, str) or not rec_rel.strip():
        errs.append(f"{prefix}: missing non-empty `target_release`.")
    elif expected_release_version is not None:
        governing_line = _governing_release_line(expected_release_version)
        rel_ok = rec_rel == expected_release_version or (
            governing_line is not None and rec_rel == governing_line
        )
        if not rel_ok and allow_earlier_release_line:
            if rec_rel == rec_rel.strip() and not rec_rel.startswith("v"):
                m_rel = SEMVER_RELEASE_RE.match(rec_rel)
                m_tgt = SEMVER_RELEASE_RE.match(expected_release_version.strip())
                if m_rel is not None and m_tgt is not None and m_rel.group("prerelease") is None:
                    evidence_semver = (
                        int(m_rel.group("major")),
                        int(m_rel.group("minor")),
                        int(m_rel.group("patch")),
                    )
                    target_semver = (
                        int(m_tgt.group("major")),
                        int(m_tgt.group("minor")),
                        int(m_tgt.group("patch")),
                    )
                    if m_tgt.group("prerelease") is not None:
                        if evidence_semver < target_semver:
                            rel_ok = True
                    elif evidence_semver <= target_semver:
                        rel_ok = True
        if not rel_ok:
            errs.append(
                f"{prefix}: target_release `{rec_rel}` != manifest release_version `{expected_release_version}`."
            )

    workflow = rec.get("workflow")
    if not isinstance(workflow, str) or not workflow.strip():
        errs.append(f"{prefix}: missing producing `workflow`.")
    if rec.get("status") != "passed":
        errs.append(f"{prefix}: status is `{rec.get('status')}` (must be `passed`).")

    rev = rec.get("release_revision")
    if not isinstance(rev, str) or not HEX_40_RE.match(rev):
        errs.append(f"{prefix}: invalid 40-hex `release_revision`.")
        rev_valid = False
    else:
        rev_valid = True

    if "tested_source_tree_sha" in rec:
        tested_sha = rec.get("tested_source_tree_sha")
        if not isinstance(tested_sha, str) or not HEX_40_RE.match(tested_sha):
            errs.append(f"{prefix}: invalid 40-hex `tested_source_tree_sha`.")
        elif expected_source_tree_sha is not None:
            sha_ok = tested_sha == expected_source_tree_sha or (
                not from_evidence_dir
                and eff_has_git
                and _verify_git_evidence_only_ancestor(
                    repo_root, tested_sha, expected_source_tree_sha, git_ancestor_cache
                )
            )
            if not sha_ok:
                errs.append(
                    f"{prefix}: tested_source_tree_sha `{tested_sha}` != expected source_tree_sha `{expected_source_tree_sha}`."
                )
    elif rev_valid and expected_source_tree_sha is not None:
        sha_ok = rev == expected_source_tree_sha or (
            not from_evidence_dir
            and eff_has_git
            and _verify_git_evidence_only_ancestor(
                repo_root, rev, expected_source_tree_sha, git_ancestor_cache
            )
        )
        if not sha_ok:
            errs.append(
                f"{prefix}: release_revision `{rev}` != expected source_tree_sha `{expected_source_tree_sha}` "
                "(post-source-tree evidence must bind via `tested_source_tree_sha`)."
            )

    rec_target = rec.get("target_triple")
    if rec_target is not None:
        if not isinstance(rec_target, str) or not rec_target.strip():
            errs.append(f"{prefix}: `target_triple` must be a non-empty string when present.")
        elif expected_target_triple is not None and rec_target != expected_target_triple:
            errs.append(
                f"{prefix}: target_triple `{rec_target}` != manifest target_triple `{expected_target_triple}`."
            )

    art_rel = rec.get("artifact_path")
    art_sha = rec.get("artifact_sha256")
    if not isinstance(art_rel, str) or not art_rel.strip() or not isinstance(art_sha, str) or not HEX_64_RE.match(art_sha):
        errs.append(f"{prefix}: missing valid `artifact_path` / 64-hex `artifact_sha256`.")
    else:
        norm_art_rel = _normalize_rel_path(art_rel)
        matched_art: dict | None = None
        if artifact_by_rel is not None and norm_art_rel is not None and norm_art_rel in artifact_by_rel:
            matched_art = artifact_by_rel[norm_art_rel]
        elif artifact_by_name is not None and art_rel in artifact_by_name:
            matched_art = artifact_by_name[art_rel]

        art_path = _resolve_evidence_artifact_file(
            repo_root,
            art_rel,
            evidence_dir=evidence_dir,
            from_evidence_dir=from_evidence_dir,
            artifacts_dir=artifacts_dir,
            prefer_artifacts_dir=matched_art is not None,
        )
        if art_path is None:
            errs.append(f"{prefix}: artifact `{art_rel}` does not exist or escapes root.")
        else:
            try:
                if artifact_sha_cache is not None and art_path in artifact_sha_cache:
                    actual_sha = artifact_sha_cache[art_path]
                else:
                    actual_sha = _sha256_regular_file_nofollow(art_path, root=_containing_root(art_path, artifacts_dir, evidence_dir, repo_root))
                    if artifact_sha_cache is not None:
                        artifact_sha_cache[art_path] = actual_sha
            except OSError as exc:
                errs.append(f"{prefix}: unable to read artifact `{art_rel}` ({exc}).")
            else:
                if actual_sha != art_sha:
                    errs.append(
                        f"{prefix}: artifact SHA-256 mismatch for `{art_rel}` (declared `{art_sha}`, actual `{actual_sha}`)."
                    )

        if expected_component_digest is not None:
            if art_sha != expected_component_digest:
                errs.append(
                    f"{prefix}: evidence artifact_sha256 `{art_sha}` != reused component_digest `{expected_component_digest}`."
                )
            rec_comp_digest = rec.get("component_digest")
            if rec_comp_digest is not None and rec_comp_digest != expected_component_digest:
                errs.append(
                    f"{prefix}: evidence component_digest `{rec_comp_digest}` != reused component_digest `{expected_component_digest}`."
                )

        if matched_art is not None and matched_art.get("sha256") != art_sha:
            errs.append(
                f"{prefix}: evidence artifact_sha256 `{art_sha}` != manifest artifact `{matched_art.get('name')}` sha256 `{matched_art.get('sha256')}`."
            )

    signer_id = rec.get("signer_key_id")
    alg = rec.get("signature_algorithm")
    ed_sig_hex = rec.get("ed25519_signature_hex")
    ml_sig_hex = rec.get("ml_dsa_87_signature_hex")
    if (
        alg != EVIDENCE_SIGNATURE_ALGORITHM
        or not isinstance(ed_sig_hex, str)
        or not HEX_128_RE.match(ed_sig_hex)
        or not isinstance(ml_sig_hex, str)
        or not HEX_9254_RE.match(ml_sig_hex)
    ):
        errs.append(f"{prefix}: missing or invalid `{EVIDENCE_SIGNATURE_ALGORITHM}` hybrid signature.")
    elif not isinstance(signer_id, str) or signer_id not in anchors:
        errs.append(f"{prefix}: untrusted signer `{signer_id}`.")
    else:
        anchor = anchors[signer_id]
        if anchor.get("status") != "active":
            errs.append(f"{prefix}: signer `{signer_id}` is not active (status=`{anchor.get('status')}`).")
        else:
            reg_ep = anchor.get("_registry_epoch")
            exp_ep = anchor.get("expires_at_epoch")
            if type(reg_ep) is int and type(exp_ep) is int and reg_ep > exp_ep:
                errs.append(
                    f"{prefix}: signer `{signer_id}` is expired (`registry_epoch` {reg_ep} > `expires_at_epoch` {exp_ep})."
                )
        allowed_wfs = anchor.get("allowed_workflows")
        if allowed_wfs is not None and (not isinstance(allowed_wfs, list) or workflow not in allowed_wfs):
            errs.append(f"{prefix}: signer `{signer_id}` is not authorized for workflow `{workflow}`.")
        ts_sha_raw = rec.get("tested_subject_sha256")
        if ts_sha_raw is not None and (not isinstance(ts_sha_raw, str) or not HEX_64_RE.match(ts_sha_raw)):
            errs.append(f"{prefix}: `tested_subject_sha256` must be a lowercase 64-hex SHA-256 string.")
        subj_digests_raw = rec.get("subject_digests")
        if subj_digests_raw is not None:
            if isinstance(subj_digests_raw, list):
                if not subj_digests_raw or not all(isinstance(sd, str) and HEX_64_RE.match(sd) for sd in subj_digests_raw):
                    errs.append(f"{prefix}: `subject_digests` list must contain only lowercase 64-hex SHA-256 strings.")
            elif isinstance(subj_digests_raw, dict):
                if not subj_digests_raw or not all(
                    isinstance(k, str) and k.strip() and isinstance(sd, str) and HEX_64_RE.match(sd)
                    for k, sd in subj_digests_raw.items()
                ):
                    errs.append(f"{prefix}: `subject_digests` object must map non-empty keys to lowercase 64-hex SHA-256 strings.")
            else:
                errs.append(f"{prefix}: `subject_digests` must be a list or object of lowercase 64-hex SHA-256 strings.")
        if not errs:
            payload = canonical_evidence_payload(rec)
            ok, verify_err = _verify_hybrid_pqc_signature_detailed(
                anchor["ed25519_public_key_hex"],
                anchor["ml_dsa_87_public_key_hex"],
                payload,
                ed_sig_hex,
                ml_sig_hex,
                repo_root=repo_root,
                pqc_verifier_bin=verify_bin,
            )
            if not ok:
                suffix = f" ({verify_err})" if verify_err else ""
                errs.append(
                    f"{prefix}: hybrid ML-DSA-87 + Ed25519 signature verification failed for signer `{signer_id}`{suffix}."
                )
            elif attested_digests is not None:
                if expected_component_digest is not None:
                    # A reused_components entry authorizes only its declared component_digest,
                    # never unrelated subject_digests from the historical evidence record.
                    if HEX_64_RE.match(expected_component_digest):
                        attested_digests.add(expected_component_digest)
                else:
                    if isinstance(art_sha, str) and HEX_64_RE.match(art_sha):
                        attested_digests.add(art_sha)
                    ts_sha = rec.get("tested_subject_sha256")
                    if isinstance(ts_sha, str) and HEX_64_RE.match(ts_sha):
                        attested_digests.add(ts_sha)
                    subj_digests = rec.get("subject_digests")
                    if isinstance(subj_digests, list):
                        for sd in subj_digests:
                            if isinstance(sd, str) and HEX_64_RE.match(sd):
                                attested_digests.add(sd)
                    elif isinstance(subj_digests, dict):
                        for sd in subj_digests.values():
                            if isinstance(sd, str) and HEX_64_RE.match(sd):
                                attested_digests.add(sd)
    return errs


def _load_suite_policy(
    gate_mode: str,
    suite_policy_path: Path | None = None,
) -> tuple[dict | None, list[str]]:
    """Load independent mandatory suite & skip-reason policy (UCC-16)."""
    if suite_policy_path is not None:
        if not suite_policy_path.is_file():
            return None, [f"suite policy file not found: `{suite_policy_path}`."]
        try:
            raw = _loads_strict_json(
                _read_text_bounded(suite_policy_path, disallow_symlink=True)
            )
        except Exception as exc:
            return None, [f"invalid suite policy JSON `{suite_policy_path}`: {exc}."]
        if not isinstance(raw, dict):
            return None, [f"suite policy `{suite_policy_path}` must be a JSON object."]
        route_pol = raw.get(gate_mode) if gate_mode in raw else raw
        if not isinstance(route_pol, dict):
            return None, [f"suite policy `{suite_policy_path}` missing object for route `{gate_mode}`."]
        return route_pol, []
    return DEFAULT_RELEASE_SUITE_POLICY.get(gate_mode), []


def check_candidate_manifest(
    repo_root: Path,
    manifest_path: Path,
    *,
    artifacts_dir: Path | None = None,
    release_version: str | None = None,
    target_release: str | None = None,
    expected_revision: str | None = None,
    verify_bin: Path | None = None,
    trust_anchors_path: Path | None = None,
    gate_mode: str | None = None,
    evidence_dir: Path | None = None,
    min_trust_floor_epoch: int | None = None,
    trust_floor_file: Path | None = None,
    require_external_trust_floor: bool = False,
    enforce_suite_policy: bool = False,
    suite_policy_path: Path | None = None,
    require_payload_coverage: bool = False,
) -> list[str]:
    """Fail-closed validation of an immutable release candidate manifest (A4-RC-001)."""
    if manifest_path.is_symlink() or not manifest_path.is_file():
        return [f"candidate manifest not found: `{manifest_path}`."]
    try:
        manifest = _loads_strict_json(
            _read_text_bounded(
                manifest_path,
                disallow_symlink=True,
                root=manifest_path.parent.resolve(),
            )
        )
    except Exception as exc:
        return [f"invalid candidate manifest JSON `{manifest_path}`: {exc}."]
    if not isinstance(manifest, dict):
        return [f"candidate manifest `{manifest_path}` must be a JSON object."]

    errors: list[str] = []
    unknown_keys = sorted(set(manifest.keys()) - _CANDIDATE_MANIFEST_ALLOWED_KEYS)
    if unknown_keys:
        errors.append(
            f"candidate manifest `{manifest_path}` contains unsupported top-level key(s): {', '.join(unknown_keys)}."
        )

    sv = manifest.get("schema_version")
    if type(sv) is not int or sv != CANDIDATE_MANIFEST_SCHEMA_VERSION:
        errors.append(
            f"candidate manifest unsupported schema_version `{sv}` (expected {CANDIDATE_MANIFEST_SCHEMA_VERSION})."
        )

    rv = manifest.get("release_version")
    rv_valid: str | None = None
    if not isinstance(rv, str) or rv.startswith("v") or not SEMVER_RELEASE_RE.match(rv):
        errors.append(f"candidate manifest invalid semver `release_version`: `{rv}`.")
    else:
        rv_valid = rv
        if release_version is not None:
            if rv != release_version:
                errors.append(
                    f"candidate manifest `release_version` `{rv}` != expected `{release_version}`."
                )
        elif target_release is not None:
            gov_line = _governing_release_line(rv_valid)
            if gov_line != target_release:
                errors.append(
                    f"candidate manifest `release_version` `{rv_valid}` governing release line `{gov_line}` != target_release `{target_release}`."
                )

    source_sha = manifest.get("source_tree_sha")
    source_sha_valid: str | None = None
    if not isinstance(source_sha, str) or not HEX_40_RE.match(source_sha):
        errors.append(f"candidate manifest invalid 40-hex `source_tree_sha`: `{source_sha}`.")
    else:
        source_sha_valid = source_sha

    if expected_revision is not None:
        if not isinstance(expected_revision, str) or not HEX_40_RE.match(expected_revision):
            errors.append(
                f"candidate manifest invalid expected_revision `{expected_revision}` (expected 40-hex SHA)."
            )
        elif source_sha_valid != expected_revision:
            errors.append(
                f"candidate manifest `source_tree_sha` `{source_sha_valid}` != expected_revision `{expected_revision}`."
            )

    target_triple = manifest.get("target_triple")
    target_triple_valid: str | None = None
    if not isinstance(target_triple, str) or not target_triple.strip():
        errors.append(f"candidate manifest missing non-empty `target_triple`.")
    else:
        target_triple_valid = target_triple

    features = manifest.get("features")
    if not isinstance(features, list):
        errors.append("candidate manifest `features` must be an array of strings.")
    else:
        seen_features: set[str] = set()
        for idx, feat in enumerate(features):
            if not isinstance(feat, str) or not feat.strip():
                errors.append(f"candidate manifest `features[{idx}]` must be a non-empty string.")
            elif feat in seen_features:
                errors.append(f"candidate manifest duplicate feature `{feat}`.")
            else:
                seen_features.add(feat)

    toolchain = manifest.get("toolchain")
    if not isinstance(toolchain, dict):
        errors.append("candidate manifest `toolchain` must be an object.")
    else:
        tc_rust = toolchain.get("rust")
        tc_profile = toolchain.get("cargo_profile")
        tc_cmake = toolchain.get("cmake_build_type")
        if not isinstance(tc_rust, str) or not tc_rust.strip():
            errors.append("candidate manifest `toolchain.rust` must be a non-empty string.")
        has_profile = "cargo_profile" in toolchain
        has_cmake = "cmake_build_type" in toolchain
        if has_profile:
            if not isinstance(tc_profile, str) or not tc_profile.strip():
                errors.append("candidate manifest `toolchain.cargo_profile` must be a non-empty string.")
        if has_cmake:
            if not isinstance(tc_cmake, str) or not tc_cmake.strip():
                errors.append("candidate manifest `toolchain.cmake_build_type` must be a non-empty string.")
        if not has_profile and not has_cmake:
            errors.append(
                "candidate manifest `toolchain.cargo_profile` (or legacy `cmake_build_type`) must be a non-empty string."
            )

    artifact_sha_cache: dict[Path, str] = {}
    artifact_by_rel: dict[str, dict] = {}
    artifact_by_name: dict[str, dict] = {}
    verified_artifact_paths: dict[str, Path] = {}
    artifacts = manifest.get("artifacts")
    if not isinstance(artifacts, list) or not artifacts:
        errors.append("candidate manifest `artifacts` must be a non-empty array.")
    else:
        seen_art_names: set[str] = set()
        seen_art_paths: set[str] = set()
        for idx, art in enumerate(artifacts):
            if not isinstance(art, dict):
                errors.append(f"candidate manifest `artifacts[{idx}]` must be an object.")
                continue
            art_unknown = sorted(set(art.keys()) - _CANDIDATE_ARTIFACT_ALLOWED_KEYS)
            if art_unknown:
                errors.append(
                    f"candidate manifest `artifacts[{idx}]` has unsupported key(s): {', '.join(art_unknown)}."
                )
            name = art.get("name")
            kind = art.get("kind")
            art_target = art.get("target")
            art_sha = art.get("sha256")
            art_path_rel = art.get("path")
            art_label = name if isinstance(name, str) and name.strip() else f"artifacts[{idx}]"

            if not isinstance(name, str) or not name.strip():
                errors.append(f"candidate manifest `artifacts[{idx}]` missing non-empty `name`.")
            elif name in seen_art_names:
                errors.append(f"candidate manifest duplicate artifact name `{name}`.")
            else:
                seen_art_names.add(name)
                artifact_by_name[name] = art

            if not isinstance(kind, str) or kind not in CANDIDATE_ARTIFACT_KINDS:
                errors.append(
                    f"candidate manifest artifact `{art_label}` has invalid `kind` `{kind}` "
                    f"(expected one of {sorted(CANDIDATE_ARTIFACT_KINDS)})."
                )
            if not isinstance(art_target, str) or not art_target.strip():
                errors.append(f"candidate manifest artifact `{art_label}` missing non-empty `target`.")
            elif target_triple_valid is not None and art_target != target_triple_valid:
                errors.append(
                    f"candidate manifest artifact `{art_label}` target `{art_target}` != manifest target_triple `{target_triple_valid}`."
                )
            if not isinstance(art_sha, str) or not HEX_64_RE.match(art_sha):
                errors.append(f"candidate manifest artifact `{art_label}` has invalid 64-hex `sha256`.")

            lookup_rel: str | None = None
            if "path" in art:
                if not isinstance(art_path_rel, str) or not art_path_rel.strip():
                    errors.append(f"candidate manifest artifact `{art_label}` `path` must be a non-empty string.")
                else:
                    norm_art_path = _normalize_rel_path(art_path_rel)
                    if norm_art_path is None:
                        errors.append(
                            f"candidate manifest artifact `{art_label}` has invalid or escaping `path`: `{art_path_rel}`."
                        )
                    elif norm_art_path in seen_art_paths:
                        errors.append(
                            f"candidate manifest duplicate artifact path `{art_path_rel}` (normalized `{norm_art_path}`)."
                        )
                    else:
                        seen_art_paths.add(norm_art_path)
                        artifact_by_rel[norm_art_path] = art
                        lookup_rel = norm_art_path
            elif artifacts_dir is not None:
                if isinstance(name, str) and name.strip():
                    norm_name_path = _normalize_rel_path(name)
                    if norm_name_path is None:
                        errors.append(
                            f"candidate manifest artifact `{art_label}` has invalid or escaping fallback path `{name}`."
                        )
                    elif norm_name_path in seen_art_paths:
                        errors.append(
                            f"candidate manifest duplicate artifact path `{name}` (normalized `{norm_name_path}`)."
                        )
                    else:
                        seen_art_paths.add(norm_name_path)
                        artifact_by_rel[norm_name_path] = art
                        lookup_rel = norm_name_path
            else:
                errors.append(
                    f"candidate manifest artifact `{art_label}` omits `path` and no `--artifacts-dir` was provided."
                )

            if lookup_rel is not None:
                if artifacts_dir is not None and (artifacts_dir.is_symlink() or not artifacts_dir.is_dir()):
                    resolved_art = None
                    errors.append(
                        f"candidate manifest artifact `{art_label}` (`{lookup_rel}`): `--artifacts-dir` must be an existing non-symlink directory (`{artifacts_dir}`)."
                    )
                    continue
                base_dir = artifacts_dir if artifacts_dir is not None else repo_root
                resolved_art = _resolve_repo_relative_file(base_dir, lookup_rel, disallow_symlink=True)
                if resolved_art is None:
                    errors.append(
                        f"candidate manifest artifact `{art_label}` (`{lookup_rel}`): file does not exist or escapes root `{base_dir}`."
                    )
                elif isinstance(art_sha, str) and HEX_64_RE.match(art_sha):
                    try:
                        actual_sha = _sha256_regular_file_nofollow(resolved_art, root=_containing_root(resolved_art, artifacts_dir, evidence_dir, repo_root))
                        artifact_sha_cache[resolved_art] = actual_sha
                    except OSError as exc:
                        errors.append(
                            f"candidate manifest artifact `{art_label}` (`{lookup_rel}`): unable to read file ({exc})."
                        )
                    else:
                        if actual_sha != art_sha:
                            errors.append(
                                f"candidate manifest artifact `{art_label}` (`{lookup_rel}`): SHA-256 mismatch "
                                f"(declared `{art_sha}`, actual `{actual_sha}`)."
                            )
                        else:
                            verified_artifact_paths[lookup_rel] = resolved_art
                            if isinstance(name, str) and name.strip():
                                verified_artifact_paths.setdefault(name, resolved_art)

    parsed_required_suites: list[tuple[str, int, int, int]] = []
    suite_skip_reasons_by_name: dict[str, list[str]] = {}
    seen_required_suites: set[str] = set()
    required_suites = manifest.get("required_suites")
    if not isinstance(required_suites, list) or not required_suites:
        errors.append("candidate manifest `required_suites` must be a non-empty array.")
    else:
        for idx, suite_entry in enumerate(required_suites):
            if not isinstance(suite_entry, dict):
                errors.append(f"candidate manifest `required_suites[{idx}]` must be an object.")
                continue
            s_unknown = sorted(set(suite_entry.keys()) - _CANDIDATE_SUITE_ALLOWED_KEYS)
            if s_unknown:
                errors.append(
                    f"candidate manifest `required_suites[{idx}]` has unsupported key(s): {', '.join(s_unknown)}."
                )
            suite_name = suite_entry.get("suite")
            executable = suite_entry.get("executable")
            runner = suite_entry.get("runner")
            passed = suite_entry.get("passed")
            failed = suite_entry.get("failed")
            skipped = suite_entry.get("skipped")
            skip_reasons = suite_entry.get("skip_reasons")
            s_label = suite_name if isinstance(suite_name, str) and suite_name.strip() else f"required_suites[{idx}]"

            is_dup_suite = False
            if not isinstance(suite_name, str) or not suite_name.strip():
                errors.append(f"candidate manifest `required_suites[{idx}]` missing non-empty `suite`.")
            elif suite_name in seen_required_suites:
                errors.append(f"candidate manifest duplicate required suite `{suite_name}`.")
                is_dup_suite = True
            else:
                seen_required_suites.add(suite_name)
            if not isinstance(executable, str) or not executable.strip():
                errors.append(f"candidate manifest suite `{s_label}` missing non-empty `executable`.")
            if not isinstance(runner, str) or not runner.strip():
                errors.append(f"candidate manifest suite `{s_label}` missing non-empty `runner`.")
            if type(passed) is not int or passed <= 0:
                errors.append(f"candidate manifest suite `{s_label}` `passed` must be an integer > 0 (got `{passed}`).")
            if type(failed) is not int or failed != 0:
                errors.append(f"candidate manifest suite `{s_label}` `failed` must be 0 (got `{failed}`).")
            if type(skipped) is not int or skipped < 0:
                errors.append(f"candidate manifest suite `{s_label}` `skipped` must be an integer >= 0 (got `{skipped}`).")
            if not isinstance(skip_reasons, list):
                errors.append(f"candidate manifest suite `{s_label}` `skip_reasons` must be an array of strings.")
            else:
                valid_reasons = 0
                for r_idx, reason in enumerate(skip_reasons):
                    if (
                        not isinstance(reason, str)
                        or not reason.strip()
                        or PLACEHOLDER_TOKEN_RE.search(reason) is not None
                    ):
                        errors.append(
                            f"candidate manifest suite `{s_label}` `skip_reasons[{r_idx}]` must be a non-empty, non-placeholder string."
                        )
                    else:
                        valid_reasons += 1
                if type(skipped) is int and skipped > 0 and valid_reasons == 0:
                    errors.append(
                        f"candidate manifest suite `{s_label}` has skipped={skipped} > 0 without explicit non-empty `skip_reasons`."
                    )
            if (
                not is_dup_suite
                and isinstance(suite_name, str)
                and suite_name.strip()
                and type(passed) is int
                and type(failed) is int
                and type(skipped) is int
            ):
                parsed_required_suites.append((suite_name, passed, failed, skipped))
                if isinstance(skip_reasons, list):
                    suite_skip_reasons_by_name[suite_name] = [
                        r for r in skip_reasons if isinstance(r, str)
                    ]

    if "reused_components" in manifest:
        reused_components = manifest["reused_components"]
        if not isinstance(reused_components, list):
            errors.append("candidate manifest `reused_components` must be an array when present.")
            reused_components = []
    else:
        reused_components = []

    effective_rv = rv_valid if rv_valid is not None else release_version
    routed_mode_from_rv: str | None = None
    routed_pre = False
    if effective_rv is not None:
        try:
            routed_mode_from_rv, _, routed_pre = resolve_release_gate_routing(effective_rv)
        except ValueError:
            routed_mode_from_rv = None
            routed_pre = False

    effective_gate_mode = gate_mode if gate_mode is not None else (routed_mode_from_rv or "release-gate")
    if gate_mode == "release-gate" and routed_pre:
        errors.append(
            f"candidate manifest prerelease `release_version` `{effective_rv}` is not allowed under `--mode release-gate` (must use `--mode rc-gate`)."
        )
    elif (
        gate_mode == "release-gate"
        and routed_mode_from_rv is not None
        and routed_mode_from_rv != "release-gate"
    ):
        errors.append(
            f"candidate manifest `release_version` `{effective_rv}` routes to `{routed_mode_from_rv}` and is not allowed under `--mode release-gate`."
        )
    is_ga_release = (
        effective_gate_mode != "rc-gate"
        and routed_mode_from_rv == "release-gate"
        and not routed_pre
    )

    has_git = (repo_root / ".git").exists()
    if (
        effective_gate_mode in ("rc-gate", "release-gate")
        and expected_revision is None
        and source_sha_valid is not None
    ):
        if has_git:
            if not _verify_git_head_revision(repo_root, source_sha_valid, {}):
                errors.append(
                    f"candidate manifest `source_tree_sha` `{source_sha_valid}` != Git HEAD (exact HEAD revision required in {effective_gate_mode})."
                )
        elif not has_git:
            errors.append(
                f"candidate manifest cannot verify `source_tree_sha` `{source_sha_valid}` in {effective_gate_mode} without a Git repository or explicit `--expected-revision`."
            )

    if "suite_report_path" not in manifest or manifest.get("suite_report_path") is None:
        errors.append(
            f"candidate manifest missing required `suite_report_path` for `{effective_gate_mode}`."
        )
    else:
        srp_raw = manifest.get("suite_report_path")
        if not isinstance(srp_raw, str) or not srp_raw.strip():
            errors.append("candidate manifest `suite_report_path` must be a non-empty string.")
        else:
            norm_srp = _normalize_rel_path(srp_raw)
            if norm_srp is None:
                errors.append(f"candidate manifest invalid `suite_report_path`: `{srp_raw}`.")
            elif norm_srp not in verified_artifact_paths:
                errors.append(
                    f"candidate manifest `suite_report_path` `{srp_raw}` must be listed in `artifacts` with a verified SHA-256 digest."
                )
            else:
                srp_file = verified_artifact_paths[norm_srp]
                try:
                    srp_text = _read_text_bounded(srp_file, disallow_symlink=True, root=_containing_root(srp_file, artifacts_dir, evidence_dir, repo_root))
                    expected_srp_sha = artifact_sha_cache.get(srp_file)
                    actual_srp_sha = hashlib.sha256(srp_text.encode("utf-8")).hexdigest()
                    if expected_srp_sha is not None and actual_srp_sha != expected_srp_sha:
                        raise ValueError(
                            f"suite_report_path SHA-256 changed after verification "
                            f"(expected {expected_srp_sha}, got {actual_srp_sha})"
                        )
                    report_obj = _loads_strict_json(srp_text)
                except Exception as exc:
                    errors.append(
                        f"candidate manifest `suite_report_path` `{srp_raw}` is not valid JSON ({exc})."
                    )
                else:
                    if (
                        not isinstance(report_obj, dict)
                        or type(report_obj.get("schema_version")) is not int
                        or report_obj.get("schema_version") != SUITE_REPORT_SCHEMA_VERSION
                    ):
                        errors.append(
                            f"candidate manifest `suite_report_path` `{srp_raw}` has unsupported schema_version "
                            f"(expected {SUITE_REPORT_SCHEMA_VERSION})."
                        )
                    else:
                        rep_suites = report_obj.get("suites")
                        if not isinstance(rep_suites, list) or not rep_suites:
                            errors.append(
                                f"candidate manifest `suite_report_path` `{srp_raw}` must contain a non-empty `suites` array."
                            )
                        else:
                            report_by_name: dict[str, tuple[int, int, int]] = {}
                            for r_idx, r_entry in enumerate(rep_suites):
                                if not isinstance(r_entry, dict):
                                    errors.append(
                                        f"candidate manifest suite report `{srp_raw}` `suites[{r_idx}]` must be an object."
                                    )
                                    continue
                                r_name = r_entry.get("name")
                                r_passed = r_entry.get("passed")
                                r_failed = r_entry.get("failed")
                                r_skipped = r_entry.get("skipped")
                                if not isinstance(r_name, str) or not r_name.strip():
                                    errors.append(
                                        f"candidate manifest suite report `{srp_raw}` `suites[{r_idx}]` missing non-empty `name`."
                                    )
                                    continue
                                if r_name in report_by_name:
                                    errors.append(
                                        f"candidate manifest suite report `{srp_raw}` duplicate suite name `{r_name}`."
                                    )
                                    continue
                                if (
                                    type(r_passed) is not int
                                    or r_passed < 0
                                    or type(r_failed) is not int
                                    or r_failed < 0
                                    or type(r_skipped) is not int
                                    or r_skipped < 0
                                ):
                                    errors.append(
                                        f"candidate manifest suite report `{srp_raw}` suite `{r_name}` has invalid integer counts."
                                    )
                                    continue
                                if r_failed != 0:
                                    errors.append(
                                        f"candidate manifest suite report `{srp_raw}` suite `{r_name}` has failed={r_failed} != 0."
                                    )
                                report_by_name[r_name] = (r_passed, r_failed, r_skipped)
                            for s_name, s_passed, s_failed, s_skipped in parsed_required_suites:
                                if s_name not in report_by_name:
                                    errors.append(
                                        f"candidate manifest suite `{s_name}` not found in hashed suite report `{srp_raw}`."
                                    )
                                else:
                                    rep_counts = report_by_name[s_name]
                                    if rep_counts != (s_passed, s_failed, s_skipped):
                                        errors.append(
                                            f"candidate manifest suite `{s_name}` counts mismatch against hashed suite report `{srp_raw}` "
                                            f"(manifest passed={s_passed}, failed={s_failed}, skipped={s_skipped}; "
                                            f"report passed={rep_counts[0]}, failed={rep_counts[1]}, skipped={rep_counts[2]})."
                                        )
                            extra_report_suites = sorted(set(report_by_name.keys()) - seen_required_suites)
                            if extra_report_suites:
                                errors.append(
                                    f"candidate manifest suite report `{srp_raw}` contains unlisted suite(s) not in `required_suites`: "
                                    f"{', '.join(extra_report_suites)}."
                                )
                            rep_sha = report_obj.get("source_tree_sha")
                            if rep_sha is not None:
                                if not isinstance(rep_sha, str) or not HEX_40_RE.match(rep_sha):
                                    errors.append(
                                        f"candidate manifest suite report `{srp_raw}` has invalid 40-hex `source_tree_sha`: `{rep_sha}`."
                                    )
                                elif source_sha_valid is not None and rep_sha != source_sha_valid:
                                    errors.append(
                                        f"candidate manifest suite report `{srp_raw}` `source_tree_sha` `{rep_sha}` != manifest `source_tree_sha` `{source_sha_valid}`."
                                    )
                            elif enforce_suite_policy or suite_policy_path is not None:
                                errors.append(
                                    f"candidate manifest suite report `{srp_raw}` missing required `source_tree_sha` under suite policy enforcement."
                                )

    if enforce_suite_policy or suite_policy_path is not None:
        suite_pol, pol_errs = _load_suite_policy(effective_gate_mode, suite_policy_path)
        if pol_errs:
            errors.extend(f"candidate manifest: {e}" for e in pol_errs)
        elif suite_pol is None:
            errors.append(
                f"candidate manifest: no independent mandatory suite policy defined for gate route `{effective_gate_mode}`."
            )
        else:
            mandatory_list = suite_pol.get("mandatory_suites", [])
            if (
                not isinstance(mandatory_list, list)
                or not mandatory_list
                or not all(isinstance(s, str) and s.strip() for s in mandatory_list)
            ):
                errors.append(
                    f"candidate manifest: suite policy for `{effective_gate_mode}` must define non-empty `mandatory_suites` of non-empty strings."
                )
            else:
                missing_mandatory = [s for s in mandatory_list if s not in seen_required_suites]
                if missing_mandatory:
                    errors.append(
                        f"candidate manifest missing mandatory policy suite(s) for `{effective_gate_mode}`: "
                        f"{', '.join(missing_mandatory)}."
                    )
            allowed_skips = suite_pol.get("allowed_skips", {})
            if not isinstance(allowed_skips, dict):
                errors.append("candidate manifest: suite policy `allowed_skips` must be an object.")
                allowed_skips = {}
            for s_name, _s_passed, _s_failed, s_skipped in parsed_required_suites:
                if s_skipped <= 0:
                    continue
                s_rule = allowed_skips.get(s_name)
                if not isinstance(s_rule, dict):
                    errors.append(
                        f"candidate manifest suite `{s_name}` has skipped={s_skipped} > 0, which is disallowed by suite policy."
                    )
                    continue
                max_sk = s_rule.get("max_skipped", 0)
                prefixes = s_rule.get("allowed_reason_prefixes", [])
                if type(max_sk) is not int or s_skipped > max_sk:
                    errors.append(
                        f"candidate manifest suite `{s_name}` skipped={s_skipped} exceeds policy `max_skipped`={max_sk}."
                    )
                if not isinstance(prefixes, list) or not prefixes:
                    errors.append(
                        f"candidate manifest suite `{s_name}` has skipped={s_skipped} but policy defines no `allowed_reason_prefixes`."
                    )
                else:
                    reasons = suite_skip_reasons_by_name.get(s_name, [])
                    normalized_reasons = [r.strip() for r in reasons if isinstance(r, str) and r.strip()]
                    unique_reasons = list(dict.fromkeys(normalized_reasons))
                    if len(unique_reasons) < s_skipped:
                        errors.append(
                            f"candidate manifest suite `{s_name}` has skipped={s_skipped} "
                            f"but only {len(unique_reasons)} unique skip_reasons (expected >= {s_skipped})."
                        )
                    for reason in reasons:
                        norm_reason = reason.strip() if isinstance(reason, str) else ""
                        if not norm_reason or not any(
                            isinstance(p, str) and p and norm_reason.startswith(p) for p in prefixes
                        ):
                            errors.append(
                                f"candidate manifest suite `{s_name}` skip reason `{reason}` is not permitted by suite policy."
                            )

    evidence_refs = manifest.get("evidence_refs")
    if not isinstance(evidence_refs, list):
        errors.append("candidate manifest `evidence_refs` must be an array of relative paths.")
        evidence_refs = []
    elif not evidence_refs and is_ga_release:
        errors.append(
            f"candidate manifest `evidence_refs` must be non-empty for final GA release `{effective_rv}`."
        )

    needs_trust_anchors = bool(evidence_refs) or bool(reused_components)
    has_external_floor_cfg = _has_external_trust_floor_config(
        min_trust_floor_epoch,
        trust_floor_file,
        require_external_trust_floor=require_external_trust_floor,
    )
    anchors: dict[str, dict] = {}
    anchors_ok = True
    if needs_trust_anchors or has_external_floor_cfg:
        ext_floor, floor_errs = _resolve_external_trust_floor(
            min_trust_floor_epoch,
            trust_floor_file,
            require_external_trust_floor=require_external_trust_floor,
        )
        if floor_errs:
            anchor_errs = floor_errs
        elif needs_trust_anchors or ext_floor is not None or require_external_trust_floor:
            if trust_anchors_path is not None:
                anchors, anchor_errs = _load_trust_anchors(
                    trust_anchors_path,
                    min_trust_floor_epoch=ext_floor,
                    disallow_symlink=True,
                    root=trust_anchors_path.parent.resolve(),
                )
            else:
                resolved_ta = _resolve_in_repo_trust_anchors(repo_root)
                if resolved_ta is None:
                    anchor_errs = [
                        f"trust anchors file `{TRUST_ANCHORS_REL}` does not resolve inside repo root."
                    ]
                else:
                    anchors, anchor_errs = _load_trust_anchors(
                        resolved_ta,
                        min_trust_floor_epoch=ext_floor,
                        disallow_symlink=True,
                        root=repo_root,
                    )
        else:
            anchor_errs = []
        if anchor_errs:
            anchors_ok = False
            errors.extend(f"candidate manifest: {e}" for e in anchor_errs)

    git_ancestor_cache: dict[tuple[str, str], bool] = {}
    attested_payload_digests: set[str] = set()
    seen_ev_refs: set[str] = set()
    for idx, ev_rel in enumerate(evidence_refs):
        if not isinstance(ev_rel, str) or not ev_rel.strip():
            errors.append(f"candidate manifest `evidence_refs[{idx}]` must be a non-empty string.")
            continue
        ev_key = _normalize_rel_path(ev_rel) or ev_rel
        if ev_key in seen_ev_refs:
            errors.append(f"candidate manifest duplicate evidence_ref `{ev_rel}`.")
            continue
        seen_ev_refs.add(ev_key)
        if anchors_ok:
            errors.extend(
                _verify_candidate_evidence_ref(
                    label="candidate manifest evidence",
                    evidence_rel=ev_rel,
                    repo_root=repo_root,
                    artifacts_dir=artifacts_dir,
                    anchors=anchors,
                    expected_release_version=rv_valid,
                    expected_source_tree_sha=source_sha_valid,
                    expected_target_triple=target_triple_valid,
                    artifact_by_rel=artifact_by_rel,
                    artifact_by_name=artifact_by_name,
                    verify_bin=verify_bin,
                    artifact_sha_cache=artifact_sha_cache,
                    evidence_dir=evidence_dir,
                    has_git=has_git,
                    git_ancestor_cache=git_ancestor_cache,
                    attested_digests=attested_payload_digests,
                )
            )

    seen_comp_ids: set[str] = set()
    for idx, comp in enumerate(reused_components):
        if not isinstance(comp, dict):
            errors.append(f"candidate manifest `reused_components[{idx}]` must be an object.")
            continue
        c_unknown = sorted(set(comp.keys()) - _CANDIDATE_REUSED_ALLOWED_KEYS)
        if c_unknown:
            errors.append(
                f"candidate manifest `reused_components[{idx}]` has unsupported key(s): {', '.join(c_unknown)}."
            )
        comp_id = comp.get("component_id")
        comp_sha = comp.get("source_tree_sha")
        comp_digest = comp.get("component_digest")
        eq_basis = comp.get("equivalence_basis")
        comp_ev_ref = comp.get("evidence_ref")
        c_label = comp_id if isinstance(comp_id, str) and comp_id.strip() else f"reused_components[{idx}]"

        if not isinstance(comp_id, str) or not comp_id.strip():
            errors.append(f"candidate manifest `reused_components[{idx}]` missing non-empty `component_id`.")
        elif comp_id in seen_comp_ids:
            errors.append(f"candidate manifest duplicate reused component_id `{comp_id}`.")
        else:
            seen_comp_ids.add(comp_id)

        comp_sha_valid: str | None = None
        if not isinstance(comp_sha, str) or not HEX_40_RE.match(comp_sha):
            errors.append(f"candidate manifest reused component `{c_label}` invalid 40-hex `source_tree_sha`.")
        else:
            comp_sha_valid = comp_sha

        comp_digest_valid: str | None = None
        if not isinstance(comp_digest, str) or not HEX_64_RE.match(comp_digest):
            errors.append(f"candidate manifest reused component `{c_label}` invalid 64-hex `component_digest`.")
        else:
            comp_digest_valid = comp_digest

        if (
            not isinstance(eq_basis, str)
            or not eq_basis.strip()
            or PLACEHOLDER_TOKEN_RE.search(eq_basis) is not None
        ):
            errors.append(
                f"candidate manifest reused component `{c_label}` missing non-empty, non-placeholder `equivalence_basis`."
            )

        if not isinstance(comp_ev_ref, str) or not comp_ev_ref.strip():
            errors.append(f"candidate manifest reused component `{c_label}` missing non-empty `evidence_ref`.")
        elif anchors_ok:
            errors.extend(
                _verify_candidate_evidence_ref(
                    label=f"candidate manifest reused component `{c_label}`",
                    evidence_rel=comp_ev_ref,
                    repo_root=repo_root,
                    artifacts_dir=artifacts_dir,
                    anchors=anchors,
                    expected_release_version=rv_valid,
                    expected_source_tree_sha=comp_sha_valid,
                    expected_target_triple=target_triple_valid,
                    expected_component_digest=comp_digest_valid,
                    allow_earlier_release_line=True,
                    verify_bin=verify_bin,
                    artifact_sha_cache=artifact_sha_cache,
                    evidence_dir=evidence_dir,
                    has_git=has_git,
                    git_ancestor_cache=git_ancestor_cache,
                    attested_digests=attested_payload_digests,
                )
            )

    if require_payload_coverage and is_ga_release and isinstance(artifacts, list):
        for art in artifacts:
            if not isinstance(art, dict):
                continue
            art_kind = art.get("kind")
            art_sha = art.get("sha256")
            art_name = art.get("name", "<unnamed>")
            if (
                art_kind in PROMOTED_PAYLOAD_KINDS
                and isinstance(art_sha, str)
                and HEX_64_RE.match(art_sha)
                and art_sha not in attested_payload_digests
            ):
                errors.append(
                    f"candidate manifest promoted payload `{art_name}` (kind=`{art_kind}`, sha256=`{art_sha}`) "
                    f"is not covered by any cryptographically verified E6 evidence record or reused_component attestation."
                )

    return errors


def _find_acpi_binary_signature(data: bytes) -> str | None:
    """Detect ACPI DSDT/SSDT/FACP binary table headers at offset 0 or embedded in payload."""
    if len(data) < 36:
        return None
    if data[:4] in ACPI_TABLE_SIGNATURES:
        return data[:4].decode("ascii")
    for sig in ACPI_TABLE_SIGNATURES:
        start = 1
        while True:
            pos = data.find(sig, start)
            if pos == -1 or pos + 36 > len(data):
                break
            table_len = int.from_bytes(data[pos + 4 : pos + 8], "little")
            if 36 <= table_len <= ACPI_MAX_PLAUSIBLE_TABLE_LEN:
                return sig.decode("ascii")
            start = pos + 1
    return None


def _png_expected_decompressed_size(
    width: int, height: int, bit_depth: int, color_type: int, interlace: int
) -> int:
    channels = PNG_COLOR_TYPE_CHANNELS_AND_DEPTHS[color_type][0]
    if interlace == 0:
        row_bytes = (width * channels * bit_depth + 7) // 8
        return height * (1 + row_bytes)
    total = 0
    for x0, y0, xstep, ystep in _PNG_ADAM7_PASSES:
        if width <= x0 or height <= y0:
            continue
        pw = (width - x0 + xstep - 1) // xstep
        ph = (height - y0 + ystep - 1) // ystep
        row_bytes = (pw * channels * bit_depth + 7) // 8
        total += ph * (1 + row_bytes)
    return total


def _normalize_asl_bytes(data: bytes, has_nul: bool | None = None) -> tuple[bytes, bytes]:
    """Strip NUL bytes (UTF-16LE/BE), ASCII-lowercase, and return (raw_lower, comment_stripped_lower)."""
    if has_nul is None:
        has_nul = b"\x00" in data
    if not has_nul:
        asl_raw = data.lower()
        if b"definitionblock" not in asl_raw and b"operationregion" not in asl_raw:
            return b"", b""
    else:
        asl_raw = data.translate(_ASCII_LOWER_TABLE, b"\x00")
    if (b"definitionblock" in asl_raw or b"operationregion" in asl_raw) and (
        b"/*" in asl_raw or b"//" in asl_raw
    ):
        asl_stripped = _IASL_COMMENT_RE.sub(
            lambda m: m.group(0) if m.group(0)[:1] in (b'"', b"'") else b" ",
            asl_raw,
        )
        if (
            b"definitionblock" in asl_raw
            and not _has_asl_definition_block(asl_raw, asl_stripped)
        ) or (
            b"operationregion" in asl_raw
            and not _has_asl_operation_region_ec(asl_raw, asl_stripped)
        ):
            asl_raw_stripped = _IASL_RAW_COMMENT_RE.sub(b" ", asl_raw)
            if (
                _DEFINITION_BLOCK_LOWER_RE.search(asl_raw_stripped) is not None
                or _OPERATION_REGION_EC_LOWER_RE.search(asl_raw_stripped) is not None
            ):
                asl_stripped = asl_stripped + b"\n" + asl_raw_stripped
        return asl_raw, asl_stripped
    return asl_raw, asl_raw


def _has_asl_definition_block(asl_raw: bytes, asl_stripped: bytes) -> bool:
    if b"definitionblock" not in asl_raw:
        return False
    if _DEFINITION_BLOCK_LOWER_RE.search(asl_raw):
        return True
    return asl_stripped is not asl_raw and _DEFINITION_BLOCK_LOWER_RE.search(asl_stripped) is not None


def _has_asl_operation_region_ec(asl_raw: bytes, asl_stripped: bytes) -> bool:
    if b"operationregion" not in asl_raw:
        return False
    if _OPERATION_REGION_EC_LOWER_RE.search(asl_raw):
        return True
    return asl_stripped is not asl_raw and _OPERATION_REGION_EC_LOWER_RE.search(asl_stripped) is not None


def _has_acpi_or_asl_signature(data: bytes) -> bool:
    """Return True if payload contains an ACPI binary table header or ASL DefinitionBlock/EC OperationRegion."""
    if _find_acpi_binary_signature(data) is not None:
        return True
    asl_raw, asl_stripped = _normalize_asl_bytes(data)
    if _has_asl_definition_block(asl_raw, asl_stripped):
        return True
    if _has_asl_operation_region_ec(asl_raw, asl_stripped):
        return True
    return False


def _decompress_png_metadata_chunk(
    chunk_type: bytes, payload: bytes, max_output: int
) -> tuple[bool, bytes | None]:
    """Parse and bounded-decompress zlib payload in PNG zTXt, iCCP, or compressed iTXt chunks."""
    if chunk_type in (b"zTXt", b"iCCP"):
        nul = payload.find(b"\x00")
        if nul <= 0 or nul + 2 > len(payload) or payload[nul + 1] != 0:
            return False, None
        compressed = payload[nul + 2 :]
    elif chunk_type == b"iTXt":
        nul1 = payload.find(b"\x00")
        if nul1 <= 0 or nul1 + 3 > len(payload):
            return False, None
        comp_flag = payload[nul1 + 1]
        comp_method = payload[nul1 + 2]
        if comp_flag not in (0, 1) or comp_method != 0:
            return False, None
        nul2 = payload.find(b"\x00", nul1 + 3)
        if nul2 == -1:
            return False, None
        nul3 = payload.find(b"\x00", nul2 + 1)
        if nul3 == -1:
            return False, None
        if comp_flag == 0:
            return True, None
        compressed = payload[nul3 + 1 :]
    else:
        return True, None

    if max_output <= 0:
        return False, None
    try:
        dec = zlib.decompressobj()
        decompressed = dec.decompress(compressed, max_output)
    except zlib.error:
        return False, None
    if not dec.eof or dec.unused_data:
        return False, None
    return True, decompressed


def _scan_png_compressed_metadata_for_leaks(
    data: bytes,
    *,
    metadata_budget: list[int] | None = None,
    start_offset: int = 0,
    _depth: int = 0,
    max_depth: int = 4,
) -> str | None:
    """Scan PNG zTXt/iCCP/compressed iTXt chunks for ACPI/ASL leaks or oversized uncompressed metadata."""
    if _depth > max_depth:
        return f"nested PNG metadata recursion depth exceeded (max {max_depth})"
    total = len(data)
    if start_offset < 0 or total - start_offset < 33 or not data.startswith(b"\x89PNG\r\n\x1a\n", start_offset):
        return None
    offset = start_offset + 8
    metadata_bytes = metadata_budget[0] if metadata_budget is not None else 0
    while offset + 12 <= total:
        length = struct.unpack_from(">I", data, offset)[0]
        chunk_type = data[offset + 4 : offset + 8]
        payload_start = offset + 8
        payload_end = payload_start + length
        chunk_end = payload_end + 4
        if chunk_end > total:
            break
        if chunk_type in (b"zTXt", b"iCCP", b"iTXt"):
            remaining = LEAK_GUARD_MAX_BINARY_BYTES - metadata_bytes
            ok, decompressed = _decompress_png_metadata_chunk(
                chunk_type, data[payload_start:payload_end], remaining + 1
            )
            if not ok:
                return f"corrupt or oversized compressed PNG `{chunk_type.decode('ascii')}` metadata chunk"
            if decompressed is not None:
                metadata_bytes += max(length, len(decompressed))
                if metadata_bytes >= LEAK_GUARD_MAX_BINARY_BYTES:
                    return f"uncompressed PNG `{chunk_type.decode('ascii')}` metadata exceeds {LEAK_GUARD_MAX_BINARY_BYTES} bytes"
                if _has_acpi_or_asl_signature(decompressed):
                    return f"ACPI/ASL signature detected in compressed PNG `{chunk_type.decode('ascii')}` metadata"
                if b"\x89PNG\r\n\x1a\n" in decompressed:
                    nested_budget = [metadata_bytes]
                    emb_pos = decompressed.find(b"\x89PNG\r\n\x1a\n", 0)
                    while emb_pos != -1:
                        nested_err = _scan_png_compressed_metadata_for_leaks(
                            decompressed,
                            metadata_budget=nested_budget,
                            start_offset=emb_pos,
                            _depth=_depth + 1,
                            max_depth=max_depth,
                        )
                        if nested_err is not None:
                            return nested_err
                        emb_pos = decompressed.find(b"\x89PNG\r\n\x1a\n", emb_pos + 8)
                    metadata_bytes = nested_budget[0]
            else:
                metadata_bytes += length
                if metadata_bytes >= LEAK_GUARD_MAX_BINARY_BYTES:
                    return f"PNG `{chunk_type.decode('ascii')}` metadata exceeds {LEAK_GUARD_MAX_BINARY_BYTES} bytes"
        elif chunk_type in PNG_METADATA_CHUNK_TYPES:
            metadata_bytes += length
            if metadata_bytes >= LEAK_GUARD_MAX_BINARY_BYTES:
                return f"PNG `{chunk_type.decode('ascii')}` metadata exceeds {LEAK_GUARD_MAX_BINARY_BYTES} bytes"
        offset = chunk_end
        if chunk_type == b"IEND":
            break
    if metadata_budget is not None:
        metadata_budget[0] = metadata_bytes
    return None


def _is_valid_png_structure(
    data: bytes,
    check_acpi: bool = True,
    *,
    max_decompressed_budget: list[int] | None = None,
    max_dimension: int | None = None,
    metadata_budget: list[int] | None = None,
) -> bool:
    """Verify strict PNG structure: IHDR, fixed chunk sizes, metadata cap, CRC32, valid IDAT zlib frame, IEND at EOF."""
    if not data.startswith(b"\x89PNG\r\n\x1a\n") or len(data) < 33:
        return False
    if check_acpi and _find_acpi_binary_signature(data) is not None:
        return False

    mv = memoryview(data)
    offset = 8
    saw_ihdr = False
    saw_idat = False
    saw_iend = False
    total = len(data)
    width = height = bit_depth = color_type = interlace = 0
    metadata_bytes = metadata_budget[0] if metadata_budget is not None else 0
    seen_unique_chunks: set[bytes] = set()
    idat_chunks: list[memoryview] = []

    while offset + 12 <= total:
        length = struct.unpack_from(">I", mv, offset)[0]
        chunk_type = data[offset + 4 : offset + 8]
        payload_start = offset + 8
        payload_end = payload_start + length
        chunk_end = payload_end + 4
        if chunk_end > total:
            return False
        if chunk_type not in PNG_STANDARD_CHUNK_TYPES:
            return False
        expected_crc = struct.unpack_from(">I", mv, payload_end)[0]
        if (zlib.crc32(mv[offset + 4 : payload_end]) & 0xFFFFFFFF) != expected_crc:
            return False
        if not saw_ihdr:
            if chunk_type != b"IHDR" or length != 13:
                return False
            width, height, bit_depth, color_type, compression, filter_method, interlace = (
                struct.unpack_from(">IIBBBBB", mv, payload_start)
            )
            if width == 0 or height == 0:
                return False
            if max_dimension is not None and (width > max_dimension or height > max_dimension):
                return False
            color_spec = PNG_COLOR_TYPE_CHANNELS_AND_DEPTHS.get(color_type)
            if (
                color_spec is None
                or bit_depth not in color_spec[1]
                or compression != 0
                or filter_method != 0
                or interlace not in (0, 1)
            ):
                return False
            saw_ihdr = True
        elif chunk_type == b"IHDR":
            return False
        elif chunk_type in PNG_FIXED_CHUNK_SIZES:
            if chunk_type in seen_unique_chunks or length != PNG_FIXED_CHUNK_SIZES[chunk_type]:
                return False
            seen_unique_chunks.add(chunk_type)
        elif chunk_type == b"PLTE":
            if chunk_type in seen_unique_chunks or not (3 <= length <= 768) or (length % 3) != 0:
                return False
            seen_unique_chunks.add(chunk_type)
        elif chunk_type == b"tRNS":
            if chunk_type in seen_unique_chunks or not (1 <= length <= 256):
                return False
            seen_unique_chunks.add(chunk_type)
        elif chunk_type == b"sBIT":
            if chunk_type in seen_unique_chunks or not (1 <= length <= 4):
                return False
            seen_unique_chunks.add(chunk_type)
        elif chunk_type == b"bKGD":
            if chunk_type in seen_unique_chunks or length not in (1, 2, 6):
                return False
            seen_unique_chunks.add(chunk_type)
        elif chunk_type == b"hIST":
            if chunk_type in seen_unique_chunks or not (2 <= length <= 512) or (length % 2) != 0:
                return False
            seen_unique_chunks.add(chunk_type)
        elif chunk_type in PNG_METADATA_CHUNK_TYPES:
            if chunk_type in (b"zTXt", b"iCCP", b"iTXt"):
                remaining = LEAK_GUARD_MAX_BINARY_BYTES - metadata_bytes
                ok, decompressed = _decompress_png_metadata_chunk(
                    chunk_type, data[payload_start:payload_end], remaining + 1
                )
                if not ok:
                    return False
                if decompressed is not None:
                    metadata_bytes += max(length, len(decompressed))
                    if metadata_bytes >= LEAK_GUARD_MAX_BINARY_BYTES:
                        return False
                    if _has_acpi_or_asl_signature(decompressed):
                        return False
                    if b"\x89PNG\r\n\x1a\n" in decompressed:
                        nested_budget = [metadata_bytes]
                        emb_pos = decompressed.find(b"\x89PNG\r\n\x1a\n", 0)
                        while emb_pos != -1:
                            if (
                                _scan_png_compressed_metadata_for_leaks(
                                    decompressed,
                                    metadata_budget=nested_budget,
                                    start_offset=emb_pos,
                                    _depth=1,
                                    max_depth=4,
                                )
                                is not None
                            ):
                                return False
                            emb_pos = decompressed.find(b"\x89PNG\r\n\x1a\n", emb_pos + 8)
                        metadata_bytes = nested_budget[0]
                else:
                    metadata_bytes += length
                    if metadata_bytes >= LEAK_GUARD_MAX_BINARY_BYTES:
                        return False
            else:
                metadata_bytes += length
                if metadata_bytes >= LEAK_GUARD_MAX_BINARY_BYTES:
                    return False
        elif chunk_type == b"IDAT":
            if length == 0:
                return False
            saw_idat = True
            idat_chunks.append(mv[payload_start:payload_end])
        offset = chunk_end
        if chunk_type == b"IEND":
            if length != 0:
                return False
            saw_iend = True
            break

    if not (saw_ihdr and saw_idat and saw_iend and offset == total):
        return False

    expected_raw = _png_expected_decompressed_size(width, height, bit_depth, color_type, interlace)
    budget_limit = (
        max_decompressed_budget[0] if max_decompressed_budget is not None else PNG_MAX_DECOMPRESSED_BYTES
    )
    if expected_raw <= 0 or expected_raw > budget_limit:
        return False
    try:
        dec = zlib.decompressobj()
        decompressed = dec.decompress(b"".join(idat_chunks), expected_raw + 1)
    except zlib.error:
        return False
    if not (dec.eof and not dec.unused_data and len(decompressed) == expected_raw):
        return False
    if max_decompressed_budget is not None:
        max_decompressed_budget[0] -= expected_raw
    if metadata_budget is not None:
        metadata_budget[0] = metadata_bytes
    return True


JPEG_SOF_MARKERS: frozenset[int] = frozenset(
    {0xC0, 0xC1, 0xC2, 0xC3, 0xC5, 0xC6, 0xC7, 0xC9, 0xCA, 0xCB, 0xCD, 0xCE, 0xCF}
)
JPEG_METADATA_MARKERS: frozenset[int] = frozenset(range(0xE0, 0xF0)) | frozenset({0xFE})
JPEG_ALLOWED_SEGMENT_MARKERS: frozenset[int] = (
    JPEG_SOF_MARKERS
    | frozenset({0xC4, 0xDA, 0xDB, 0xDC, 0xDD})
    | JPEG_METADATA_MARKERS
)
WEBP_ALLOWED_CHUNKS: frozenset[bytes] = frozenset(
    {b"VP8 ", b"VP8L", b"VP8X", b"ANIM", b"ANMF", b"ALPH", b"ICCP", b"EXIF", b"XMP "}
)
WEBP_METADATA_CHUNKS: frozenset[bytes] = frozenset({b"EXIF", b"XMP ", b"ICCP"})
ICNS_PNG_OR_JP2_TYPES: frozenset[bytes] = frozenset(
    {
        b"ic04",
        b"ic05",
        b"ic07",
        b"ic08",
        b"ic09",
        b"ic10",
        b"ic11",
        b"ic12",
        b"ic13",
        b"ic14",
        b"icp4",
        b"icp5",
        b"icp6",
    }
)
ICNS_EXACT_MASK_SIZES: dict[bytes, int] = {
    b"s8mk": 256,
    b"l8mk": 1024,
    b"h8mk": 2304,
    b"t8mk": 16384,
}
ICNS_LEGACY_MAX_PAYLOAD: dict[bytes, int] = {
    b"is32": 4096,
    b"il32": 16384,
    b"ih32": 32768,
    b"it32": 65536,
    b"TOC ": 4096,
}


def _is_valid_jpeg_structure(
    data: bytes,
    check_acpi: bool = True,
    *,
    metadata_budget: list[int] | None = None,
) -> bool:
    """Walk allowlisted JPEG markers from SOI and require valid SOF, bounded APPn/COM, SOS, and EOI at exact EOF."""
    if check_acpi and _find_acpi_binary_signature(data) is not None:
        return False
    total = len(data)
    if total < 4 or not data.startswith(b"\xff\xd8\xff"):
        return False
    offset = 2
    saw_sof = False
    sof_nf = 0
    sof_width = 0
    sof_height = 0
    saw_sos = False
    saw_dnl = False
    sos_count = 0
    metadata_bytes = metadata_budget[0] if metadata_budget is not None else 0
    table_bytes = 0
    bitstream_bytes = 0
    while offset < total:
        if data[offset] != 0xFF:
            return False
        ff_start = offset
        while offset < total and data[offset] == 0xFF:
            offset += 1
        if offset >= total:
            return False
        ff_fill = offset - ff_start - 1
        if ff_fill > 0:
            table_bytes += ff_fill
            if metadata_bytes + table_bytes >= LEAK_GUARD_MAX_BINARY_BYTES:
                return False
        marker = data[offset]
        offset += 1
        if marker == 0x00 or marker == 0xD8:
            return False
        if marker == 0xD9:  # EOI
            if offset == total and saw_sof and saw_sos:
                if metadata_budget is not None:
                    metadata_budget[0] = metadata_bytes + table_bytes
                return True
            return False
        if marker not in JPEG_ALLOWED_SEGMENT_MARKERS:
            return False
        if offset + 2 > total:
            return False
        seg_len = struct.unpack(">H", data[offset : offset + 2])[0]
        if seg_len < 2 or offset + seg_len > total:
            return False
        if marker in JPEG_METADATA_MARKERS:
            metadata_bytes += seg_len
            if metadata_bytes + table_bytes >= LEAK_GUARD_MAX_BINARY_BYTES:
                return False
        elif marker in (0xC4, 0xDB):  # DHT, DQT
            table_bytes += seg_len
            if metadata_bytes + table_bytes >= LEAK_GUARD_MAX_BINARY_BYTES:
                return False
        elif marker in (0xDC, 0xDD):  # DNL, DRI
            if seg_len != 4:
                return False
            if marker == 0xDC:
                if saw_dnl:
                    return False
                saw_dnl = True
            table_bytes += seg_len
            if metadata_bytes + table_bytes >= LEAK_GUARD_MAX_BINARY_BYTES:
                return False
        elif marker in JPEG_SOF_MARKERS:
            if saw_sof or seg_len < 11:
                return False
            height, width = struct.unpack_from(">HH", data, offset + 3)
            nf = data[offset + 7]
            if height == 0 or width == 0 or nf < 1 or seg_len != 8 + 3 * nf:
                return False
            saw_sof = True
            sof_nf = nf
            sof_width = width
            sof_height = height
        elif marker == 0xDA:  # SOS
            if not saw_sof or seg_len < 8:
                return False
            ns = data[offset + 2]
            if not (1 <= ns <= min(sof_nf, 4)) or seg_len != 6 + 2 * ns:
                return False
            sos_count += 1
            if sos_count > 64:
                return False
            table_bytes += seg_len
            if metadata_bytes + table_bytes >= LEAK_GUARD_MAX_BINARY_BYTES:
                return False
        offset += seg_len
        if marker == 0xDA:  # SOS: scan entropy-coded data to next non-RST marker
            saw_sos = True
            scan_start = offset
            while offset < total:
                ff_pos = data.find(b"\xff", offset)
                if ff_pos == -1:
                    return False
                next_pos = ff_pos + 1
                while next_pos < total and data[next_pos] == 0xFF:
                    next_pos += 1
                if next_pos >= total:
                    return False
                next_marker = data[next_pos]
                if (next_marker == 0x00 and next_pos == ff_pos + 1) or (0xD0 <= next_marker <= 0xD7):
                    offset = next_pos + 1
                    continue
                if next_marker == 0x00:
                    return False
                bitstream_bytes += ff_pos - scan_start
                if bitstream_bytes > max(4096, sof_width * sof_height * 4):
                    return False
                offset = ff_pos
                break
            else:
                return False
    return False


def _is_valid_ico_dib(data: bytes, img_offset: int, size: int) -> bool:
    """Validate BITMAPINFOHEADER fields and expected XOR+AND pixel payload size for an ICO DIB entry."""
    if size < 40:
        return False
    (
        bi_size,
        bi_width,
        bi_height,
        bi_planes,
        bi_bit_count,
        bi_compression,
        _bi_size_image,
        _bi_xppm,
        _bi_yppm,
        bi_clr_used,
        _bi_clr_important,
    ) = struct.unpack_from("<IiiHHIIiiII", data, img_offset)
    if bi_size != 40:
        return False
    if bi_width <= 0 or bi_width > 256 or bi_height <= 0 or bi_height > 512 or (bi_height % 2) != 0:
        return False
    if bi_planes != 1 or bi_bit_count not in (1, 4, 8, 16, 24, 32) or bi_compression != 0:
        return False
    height = bi_height // 2
    if bi_bit_count <= 8:
        max_colors = 1 << bi_bit_count
        if bi_clr_used > max_colors:
            return False
        palette_bytes = (bi_clr_used if bi_clr_used > 0 else max_colors) * 4
    else:
        palette_bytes = 0
    xor_stride = ((bi_width * bi_bit_count + 31) // 32) * 4
    and_stride = ((bi_width + 31) // 32) * 4
    xor_only = 40 + palette_bytes + xor_stride * height
    full_expected = xor_only + and_stride * height
    return (xor_only <= size <= xor_only + 16) or (full_expected <= size <= full_expected + 64)


def _is_valid_ico_structure(
    data: bytes,
    check_acpi: bool = True,
    *,
    metadata_budget: list[int] | None = None,
    validated_png_offsets: set[int] | None = None,
) -> bool:
    """Validate ICONDIR header, entry bounds, entry payloads (PNG or DIB), non-overlapping spans, and EOF coverage."""
    if check_acpi and _find_acpi_binary_signature(data) is not None:
        return False
    total = len(data)
    if total < 22 or data[:4] != b"\x00\x00\x01\x00":
        return False
    count = struct.unpack_from("<H", data, 4)[0]
    if count == 0 or count > 256:
        return False
    dir_end = 6 + count * 16
    if dir_end > total:
        return False
    spans: list[tuple[int, int]] = []
    for idx in range(count):
        entry_off = 6 + idx * 16
        size, img_offset = struct.unpack_from("<II", data, entry_off + 8)
        if size == 0 or img_offset < dir_end or img_offset + size > total:
            return False
        spans.append((img_offset, img_offset + size))
    spans.sort()
    covered_bytes = dir_end
    prev_end = dir_end
    for start, end in spans:
        if start < prev_end:
            return False
        covered_bytes += end - start
        prev_end = end
    if (total - covered_bytes) > 64:
        return False
    decomp_budget = [PNG_MAX_DECOMPRESSED_BYTES]
    meta_budget = [metadata_budget[0]] if metadata_budget is not None else [0]
    png_offsets: set[int] = set()
    for start, end in spans:
        size = end - start
        if data.startswith(b"\x89PNG\r\n\x1a\n", start, end):
            if not _is_valid_png_structure(
                data[start:end],
                check_acpi=False,
                max_decompressed_budget=decomp_budget,
                max_dimension=256,
                metadata_budget=meta_budget,
            ):
                return False
            png_offsets.add(start)
        else:
            if size > decomp_budget[0] or not _is_valid_ico_dib(data, start, size):
                return False
            decomp_budget[0] -= size
    if metadata_budget is not None:
        metadata_budget[0] = meta_budget[0]
    if validated_png_offsets is not None:
        validated_png_offsets.update(png_offsets)
    return True


def _is_valid_webp_structure(
    data: bytes,
    check_acpi: bool = True,
    *,
    metadata_budget: list[int] | None = None,
) -> bool:
    """Walk WebP RIFF chunks to exact EOF, requiring allowlisted FourCCs, bounded metadata/ALPH, and valid bitstreams."""
    if check_acpi and _find_acpi_binary_signature(data) is not None:
        return False
    total = len(data)
    if total < 12 or data[:4] != b"RIFF" or data[8:12] != b"WEBP":
        return False
    if struct.unpack("<I", data[4:8])[0] + 8 != total:
        return False
    offset = 12
    saw_bitstream = False
    saw_single_frame = False
    saw_anmf = False
    anmf_count = 0
    total_anmf_bitstream = 0
    total_anmf_pixels = 0
    metadata_bytes = metadata_budget[0] if metadata_budget is not None else 0
    alph_bytes = 0
    seen_unique_chunks: set[bytes] = set()
    while offset < total:
        if offset + 8 > total:
            return False
        fourcc = data[offset : offset + 4]
        chunk_size = struct.unpack("<I", data[offset + 4 : offset + 8])[0]
        if fourcc not in WEBP_ALLOWED_CHUNKS:
            return False
        padded_size = chunk_size + (chunk_size & 1)
        payload_start = offset + 8
        chunk_end = payload_start + padded_size
        if chunk_end > total:
            return False
        if fourcc == b"VP8X":
            if fourcc in seen_unique_chunks or chunk_size != 10:
                return False
            seen_unique_chunks.add(fourcc)
        elif fourcc == b"ANIM":
            if fourcc in seen_unique_chunks or chunk_size != 6:
                return False
            seen_unique_chunks.add(fourcc)
        elif fourcc in WEBP_METADATA_CHUNKS:
            metadata_bytes += chunk_size
            if metadata_bytes + alph_bytes >= LEAK_GUARD_MAX_BINARY_BYTES:
                return False
        elif fourcc == b"ALPH":
            if fourcc in seen_unique_chunks or chunk_size < 1:
                return False
            seen_unique_chunks.add(fourcc)
            alph_bytes += chunk_size
            if metadata_bytes + alph_bytes >= LEAK_GUARD_MAX_BINARY_BYTES:
                return False
        elif fourcc == b"VP8 ":
            if saw_single_frame or saw_anmf:
                return False
            # RFC 6386 keyframe: frame_type bit 0 == 0, start code 0x9d 0x01 0x2a at bytes 3..6, non-zero 14-bit width/height at 6..10.
            if (
                chunk_size < 10
                or (data[payload_start] & 1) != 0
                or data[payload_start + 3 : payload_start + 6] != b"\x9d\x01\x2a"
            ):
                return False
            vp8_w = struct.unpack_from("<H", data, payload_start + 6)[0] & 0x3FFF
            vp8_h = struct.unpack_from("<H", data, payload_start + 8)[0] & 0x3FFF
            if vp8_w == 0 or vp8_h == 0 or chunk_size > max(4096, vp8_w * vp8_h * 4):
                return False
            saw_single_frame = True
            saw_bitstream = True
        elif fourcc == b"VP8L":
            if saw_single_frame or saw_anmf:
                return False
            # WebP lossless bitstream signature byte 0x2f at offset 0 and 3-bit version_number == 0.
            if chunk_size < 5 or data[payload_start] != 0x2F or (data[payload_start + 4] >> 5) != 0:
                return False
            vp8l_bits = struct.unpack_from("<I", data, payload_start + 1)[0]
            vp8l_w = (vp8l_bits & 0x3FFF) + 1
            vp8l_h = ((vp8l_bits >> 14) & 0x3FFF) + 1
            if chunk_size > max(4096, vp8l_w * vp8l_h * 4):
                return False
            saw_single_frame = True
            saw_bitstream = True
        elif fourcc == b"ANMF":
            if (
                saw_single_frame
                or b"VP8X" not in seen_unique_chunks
                or b"ANIM" not in seen_unique_chunks
            ):
                return False
            anmf_count += 1
            if anmf_count > 256:
                return False
            # ANMF payload is a 16-byte frame header followed by RIFF sub-chunks (ALPH, VP8 , VP8L).
            if chunk_size < 24:
                return False
            sub_off = payload_start + 16
            sub_end = payload_start + chunk_size
            saw_frame_bitstream = False
            saw_frame_alph = False
            while sub_off < sub_end:
                if sub_off + 8 > sub_end:
                    return False
                sub_fourcc = data[sub_off : sub_off + 4]
                sub_size = struct.unpack("<I", data[sub_off + 4 : sub_off + 8])[0]
                sub_payload = sub_off + 8
                sub_next = sub_payload + sub_size + (sub_size & 1)
                if sub_next == sub_end + 1 and (sub_size & 1) == 1:
                    sub_next = sub_end
                elif sub_next > sub_end:
                    return False
                if sub_fourcc == b"VP8 ":
                    if saw_frame_bitstream:
                        return False
                    if (
                        sub_size < 10
                        or (data[sub_payload] & 1) != 0
                        or data[sub_payload + 3 : sub_payload + 6] != b"\x9d\x01\x2a"
                    ):
                        return False
                    sub_w = struct.unpack_from("<H", data, sub_payload + 6)[0] & 0x3FFF
                    sub_h = struct.unpack_from("<H", data, sub_payload + 8)[0] & 0x3FFF
                    if sub_w == 0 or sub_h == 0 or sub_size > max(4096, sub_w * sub_h * 4):
                        return False
                    total_anmf_bitstream += sub_size
                    total_anmf_pixels += sub_w * sub_h
                    if total_anmf_bitstream > max(4096, total_anmf_pixels * 4):
                        return False
                    saw_frame_bitstream = True
                elif sub_fourcc == b"VP8L":
                    if saw_frame_bitstream:
                        return False
                    if sub_size < 5 or data[sub_payload] != 0x2F or (data[sub_payload + 4] >> 5) != 0:
                        return False
                    sub_bits = struct.unpack_from("<I", data, sub_payload + 1)[0]
                    sub_w = (sub_bits & 0x3FFF) + 1
                    sub_h = ((sub_bits >> 14) & 0x3FFF) + 1
                    if sub_size > max(4096, sub_w * sub_h * 4):
                        return False
                    total_anmf_bitstream += sub_size
                    total_anmf_pixels += sub_w * sub_h
                    if total_anmf_bitstream > max(4096, total_anmf_pixels * 4):
                        return False
                    saw_frame_bitstream = True
                elif sub_fourcc == b"ALPH":
                    if saw_frame_alph or sub_size < 1:
                        return False
                    saw_frame_alph = True
                    alph_bytes += sub_size
                    if metadata_bytes + alph_bytes >= LEAK_GUARD_MAX_BINARY_BYTES:
                        return False
                else:
                    return False
                sub_off = sub_next
            if not saw_frame_bitstream or sub_off != sub_end:
                return False
            saw_anmf = True
            saw_bitstream = True
        offset = chunk_end
    if not (saw_bitstream and offset == total):
        return False
    if metadata_budget is not None:
        metadata_budget[0] = metadata_bytes + alph_bytes
    return True


JP2_ALLOWED_BOXES = frozenset({b"jP  ", b"ftyp", b"jp2h", b"jp2c"})
JP2H_ALLOWED_SUBBOXES = frozenset({b"ihdr", b"bpcc", b"colr", b"pclr", b"cmap", b"cdef", b"res "})
JP2H_UNIQUE_SUBBOXES = frozenset({b"colr", b"cdef", b"bpcc"})


def _is_valid_jp2_structure(
    data: bytes,
    check_acpi: bool = True,
    *,
    max_decompressed_budget: list[int] | None = None,
    metadata_budget: list[int] | None = None,
) -> bool:
    """Walk ISO/IEC 15444-1 JP2 boxes to exact EOF, validating allowlisted boxes, ftyp, jp2h/ihdr, and jp2c SOC+SIZ+COD+QCD+SOT..EOC."""
    if check_acpi and _find_acpi_binary_signature(data) is not None:
        return False
    total = len(data)
    if total < 40 or not data.startswith(b"\x00\x00\x00\x0cjP  \r\n\x87\n"):
        return False
    offset = 0
    seen: set[bytes] = set()
    valid_ftyp = False
    valid_jp2h = False
    valid_jp2c = False
    ihdr_width = 0
    ihdr_height = 0
    ihdr_nc = 0
    siz_width = 0
    siz_height = 0
    siz_csiz = 0
    non_ihdr_bytes = metadata_budget[0] if metadata_budget is not None else 0
    while offset < total:
        if offset + 8 > total:
            return False
        box_len = struct.unpack_from(">I", data, offset)[0]
        box_type = data[offset + 4 : offset + 8]
        if box_type not in JP2_ALLOWED_BOXES:
            return False
        if box_type == b"jP  " and (offset != 0 or box_len != 12):
            return False
        if box_len == 0:
            header_len = 8
            box_end = total
        elif box_len == 1:
            if offset + 16 > total:
                return False
            ext_len = struct.unpack_from(">Q", data, offset + 8)[0]
            if ext_len < 16:
                return False
            header_len = 16
            box_end = offset + ext_len
        elif box_len < 8:
            return False
        else:
            header_len = 8
            box_end = offset + box_len
        if box_end > total:
            return False
        payload_start = offset + header_len
        payload_len = box_end - payload_start
        if box_type == b"ftyp":
            if (
                valid_ftyp
                or offset != 12
                or payload_len < 8
                or payload_len > 256
                or (payload_len - 8) % 4 != 0
            ):
                return False
            brand = data[payload_start : payload_start + 4]
            compat = [
                data[i : i + 4] for i in range(payload_start + 8, box_end, 4)
            ]
            if brand != b"jp2 " and b"jp2 " not in compat:
                return False
            valid_ftyp = True
        elif box_type == b"jp2h":
            if valid_jp2h:
                return False
            sub_off = payload_start
            saw_ihdr = False
            seen_unique_subboxes: set[bytes] = set()
            while sub_off < box_end:
                if sub_off + 8 > box_end:
                    return False
                sub_len = struct.unpack_from(">I", data, sub_off)[0]
                sub_type = data[sub_off + 4 : sub_off + 8]
                if sub_type not in JP2H_ALLOWED_SUBBOXES:
                    return False
                if sub_len == 0:
                    sub_len = box_end - sub_off
                if sub_len < 8 or sub_off + sub_len > box_end:
                    return False
                if sub_type == b"ihdr":
                    if saw_ihdr or sub_len != 22:
                        return False
                    height, width, nc = struct.unpack_from(">IIH", data, sub_off + 8)
                    if height == 0 or width == 0 or nc == 0:
                        return False
                    ihdr_width = width
                    ihdr_height = height
                    ihdr_nc = nc
                    saw_ihdr = True
                else:
                    if sub_type in JP2H_UNIQUE_SUBBOXES:
                        if sub_type in seen_unique_subboxes:
                            return False
                        seen_unique_subboxes.add(sub_type)
                    non_ihdr_bytes += sub_len
                    if non_ihdr_bytes >= LEAK_GUARD_MAX_BINARY_BYTES:
                        return False
                sub_off += sub_len
            if sub_off != box_end or not saw_ihdr:
                return False
            valid_jp2h = True
        elif box_type == b"jp2c":
            # JPEG 2000 codestream must start with SOC (0xFF4F) + SIZ (0xFF51), contain COD+QCD+SOT, and end with EOC (0xFFD9).
            if valid_jp2c:
                return False
            if (
                payload_len < 47
                or data[payload_start : payload_start + 4] != b"\xff\x4f\xff\x51"
                or data[box_end - 2 : box_end] != b"\xff\xd9"
            ):
                return False
            l_siz = struct.unpack_from(">H", data, payload_start + 4)[0]
            if l_siz < 41 or 4 + l_siz + 2 > payload_len:
                return False
            xsiz, ysiz, xosiz, yosiz = struct.unpack_from(">IIII", data, payload_start + 8)
            if xsiz == 0 or ysiz == 0 or xosiz >= xsiz or yosiz >= ysiz:
                return False
            csiz = struct.unpack_from(">H", data, payload_start + 40)[0]
            if csiz < 1 or l_siz != 38 + 3 * csiz:
                return False
            siz_width = xsiz - xosiz
            siz_height = ysiz - yosiz
            siz_csiz = csiz
            if payload_len > max(4096, siz_width * siz_height * 4):
                return False
            cs_pos = payload_start + 4 + l_siz
            cs_end = box_end - 2
            saw_cod = False
            saw_qcd = False
            saw_sot = False
            while cs_pos + 4 <= cs_end:
                if data[cs_pos] != 0xFF:
                    return False
                marker = data[cs_pos + 1]
                if marker == 0x90:  # SOT
                    lsot = struct.unpack_from(">H", data, cs_pos + 2)[0]
                    if lsot != 10 or cs_pos + 2 + lsot > cs_end:
                        return False
                    saw_sot = True
                    break
                seg_len = struct.unpack_from(">H", data, cs_pos + 2)[0]
                if seg_len < 2 or cs_pos + 2 + seg_len > cs_end:
                    return False
                if marker == 0x52:  # COD
                    saw_cod = True
                elif marker == 0x5C:  # QCD
                    saw_qcd = True
                cs_pos += 2 + seg_len
            if not (saw_cod and saw_qcd and saw_sot):
                return False
            valid_jp2c = True
        seen.add(box_type)
        offset = box_end
    if not (
        offset == total
        and b"jP  " in seen
        and valid_ftyp
        and valid_jp2h
        and valid_jp2c
        and ihdr_width == siz_width
        and ihdr_height == siz_height
        and ihdr_nc == siz_csiz
    ):
        return False
    if max_decompressed_budget is not None:
        jp2_est = ihdr_width * ihdr_height * max(ihdr_nc, 1)
        if jp2_est <= 0 or jp2_est > max_decompressed_budget[0]:
            return False
        max_decompressed_budget[0] -= jp2_est
    if metadata_budget is not None:
        metadata_budget[0] = non_ihdr_bytes
    return True


def _is_valid_icns_structure(
    data: bytes,
    check_acpi: bool = True,
    *,
    metadata_budget: list[int] | None = None,
    validated_png_offsets: set[int] | None = None,
) -> bool:
    """Walk ICNS elements to exact EOF, requiring allowlisted Apple OSTypes and valid payloads."""
    if check_acpi and _find_acpi_binary_signature(data) is not None:
        return False
    total = len(data)
    if total < 8 or data[:4] != b"icns":
        return False
    if struct.unpack_from(">I", data, 4)[0] != total:
        return False
    offset = 8
    elem_count = 0
    saw_image = False
    legacy_mask_bytes = 0
    decomp_budget = [PNG_MAX_DECOMPRESSED_BYTES]
    meta_budget = [metadata_budget[0]] if metadata_budget is not None else [0]
    png_offsets: set[int] = set()
    seen_ostypes: set[bytes] = set()
    while offset < total:
        if offset + 8 > total:
            return False
        ostype = data[offset : offset + 4]
        if ostype in seen_ostypes:
            return False
        seen_ostypes.add(ostype)
        elem_len = struct.unpack_from(">I", data, offset + 4)[0]
        if elem_len < 8 or offset + elem_len > total:
            return False
        payload_start = offset + 8
        payload_end = offset + elem_len
        payload_len = payload_end - payload_start
        if ostype in ICNS_PNG_OR_JP2_TYPES:
            if data.startswith(b"\x89PNG\r\n\x1a\n", payload_start, payload_end):
                if not _is_valid_png_structure(
                    data[payload_start:payload_end],
                    check_acpi=False,
                    max_decompressed_budget=decomp_budget,
                    metadata_budget=meta_budget,
                ):
                    return False
                png_offsets.add(payload_start)
            elif data.startswith(b"\x00\x00\x00\x0cjP  \r\n\x87\n", payload_start, payload_end):
                if not _is_valid_jp2_structure(
                    data[payload_start:payload_end],
                    check_acpi=False,
                    max_decompressed_budget=decomp_budget,
                    metadata_budget=meta_budget,
                ):
                    return False
            else:
                return False
            saw_image = True
        elif ostype == b"icnV":
            if payload_len != 4:
                return False
        elif ostype == b"TOC ":
            if payload_len == 0 or payload_len > ICNS_LEGACY_MAX_PAYLOAD[ostype] or (payload_len % 8) != 0:
                return False
            legacy_mask_bytes += payload_len
            meta_budget[0] += payload_len
        elif ostype in ICNS_EXACT_MASK_SIZES:
            if payload_len != ICNS_EXACT_MASK_SIZES[ostype]:
                return False
            legacy_mask_bytes += payload_len
            meta_budget[0] += payload_len
        elif ostype in ICNS_LEGACY_MAX_PAYLOAD:
            if payload_len == 0 or payload_len > ICNS_LEGACY_MAX_PAYLOAD[ostype]:
                return False
            if ostype == b"it32" and (
                payload_len <= 4 or data[payload_start : payload_start + 4] != b"\x00\x00\x00\x00"
            ):
                return False
            legacy_mask_bytes += payload_len
            meta_budget[0] += payload_len
            saw_image = True
        else:
            return False
        if legacy_mask_bytes >= LEAK_GUARD_MAX_BINARY_BYTES or meta_budget[0] >= LEAK_GUARD_MAX_BINARY_BYTES:
            return False
        offset = payload_end
        elem_count += 1
    if not (saw_image and elem_count >= 1 and offset == total):
        return False
    if metadata_budget is not None:
        metadata_budget[0] = meta_budget[0]
    if validated_png_offsets is not None:
        validated_png_offsets.update(png_offsets)
    return True


def _has_valid_image_magic(
    suffix: str,
    data: bytes,
    check_acpi: bool = True,
    *,
    metadata_budget: list[int] | None = None,
    validated_png_offsets: set[int] | None = None,
) -> bool:
    """Validate magic bytes and structural integrity for allowlisted image extensions."""
    if check_acpi and _find_acpi_binary_signature(data) is not None:
        return False
    if suffix == ".png":
        if not _is_valid_png_structure(data, check_acpi=False, metadata_budget=metadata_budget):
            return False
        if validated_png_offsets is not None:
            validated_png_offsets.add(0)
        return True
    if suffix in (".jpg", ".jpeg"):
        return _is_valid_jpeg_structure(data, check_acpi=False, metadata_budget=metadata_budget)
    if suffix == ".webp":
        return _is_valid_webp_structure(data, check_acpi=False, metadata_budget=metadata_budget)
    if suffix == ".ico":
        return _is_valid_ico_structure(
            data,
            check_acpi=False,
            metadata_budget=metadata_budget,
            validated_png_offsets=validated_png_offsets,
        )
    if suffix == ".icns":
        return _is_valid_icns_structure(
            data,
            check_acpi=False,
            metadata_budget=metadata_budget,
            validated_png_offsets=validated_png_offsets,
        )
    return False


def _list_tracked_files(repo_root: Path) -> list[str]:
    """Return git-tracked and untracked non-ignored relative paths (or walk repo_root when not a git repo)."""
    safe_dir = f"safe.directory={repo_root.resolve()}"
    git_err: str | None = None
    try:
        proc = subprocess.run(
            [
                "git",
                "-c",
                safe_dir,
                "-C",
                str(repo_root),
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
            ],
            capture_output=True,
            check=False,
            timeout=30,
            env=_clean_git_env(),
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        proc = None
        git_err = str(exc)
    if proc is not None and proc.returncode == 0:
        raw = proc.stdout.decode("utf-8", errors="surrogateescape")
        return list(dict.fromkeys(rel for rel in raw.split("\0") if rel))
    if (repo_root / ".git").exists():
        if proc is not None:
            stderr_msg = proc.stderr.decode("utf-8", errors="replace").strip()
            detail = f"exit code {proc.returncode}" + (f": {stderr_msg}" if stderr_msg else "")
        else:
            detail = git_err or "unknown error"
        raise RuntimeError(f"git ls-files failed in `{repo_root}` ({detail}).")
    rels: list[str] = []
    _fallback_skip_prefixes = (
        ".git/",
        ".ccache/",
        "build/",
        "target/",
        "tools/target/",
        "crates/ucc-ui/target/",
        "crates/ucc-i18n/target/",
        "dist/",
        "vendor/",
        "ci-interop/",
        "release-assets/",
        "arch-pages-site/",
    )
    root_str = str(repo_root)
    for dirpath, dirnames, filenames in os.walk(root_str):
        rel_dir = os.path.relpath(dirpath, root_str).replace("\\", "/")
        rel_dir_prefix = "" if rel_dir == "." else f"{rel_dir}/"
        kept_dirs: list[str] = []
        for d in sorted(dirnames):
            cand = f"{rel_dir_prefix}{d}/"
            if (
                cand.startswith(_fallback_skip_prefixes)
                or cand.startswith("build-")
                or cand.startswith("cmake-build-")
            ):
                continue
            kept_dirs.append(d)
        dirnames[:] = kept_dirs
        for fname in sorted(filenames):
            full = os.path.join(dirpath, fname)
            if os.path.isfile(full):
                rel = f"{rel_dir_prefix}{fname}"
                rels.append(rel)
    return rels


def check_firmware_leak_guard(
    repo_root: Path,
    tracked_files: list[str] | None = None,
) -> list[str]:
    """Firmware/AML Leak-Guard (B5 / C07): block firmware dumps, large binary blobs, and ASL leaks."""
    errors: list[str] = []
    if tracked_files is None:
        try:
            files = _list_tracked_files(repo_root)
        except RuntimeError as exc:
            return [f"Leak-Guard (B5): {exc}"]
    else:
        files = tracked_files

    root_resolved = repo_root.resolve()
    root_str = str(root_resolved)
    verified_dirs: dict[str, bool] = {"": True}
    for rel in files:
        if "\x00" in rel:
            errors.append(
                f"Leak-Guard (B5): invalid path containing NUL byte: `{rel!r}`."
            )
            continue
        rel_posix = posixpath.normpath(rel.replace("\\", "/"))
        if rel_posix.startswith("/") or rel_posix == ".." or rel_posix.startswith("../"):
            errors.append(
                f"Leak-Guard (B5): invalid path outside repository root: `{rel}`."
            )
            continue
        base_name = posixpath.basename(rel_posix)
        suffix = os.path.splitext(base_name)[1].lower()
        forbidden_ext = suffix or (base_name.lower() if base_name.startswith(".") else "")
        if (
            forbidden_ext in LEAK_GUARD_FORBIDDEN_EXTENSIONS
            and rel_posix not in LEAK_GUARD_ALLOWED_DESIGN_ASSETS
        ):
            errors.append(
                f"Leak-Guard (B5): forbidden firmware/AML extension `{forbidden_ext}` in tracked file `{rel_posix}`."
            )

        full_path = os.path.join(root_str, rel_posix)
        if os.path.islink(full_path) or not os.path.isfile(full_path):
            continue
        parent_rel = posixpath.dirname(rel_posix)
        parent_ok = verified_dirs.get(parent_rel)
        if parent_ok is None:
            try:
                Path(os.path.join(root_str, parent_rel)).resolve().relative_to(root_resolved)
                parent_ok = True
            except (ValueError, OSError):
                parent_ok = False
            verified_dirs[parent_rel] = parent_ok
        if not parent_ok:
            errors.append(
                f"Leak-Guard (B5): invalid path outside repository root: `{rel}`."
            )
            continue

        max_read_bytes = 16 * 1024 * 1024
        try:
            with open(
                full_path,
                "rb",
                opener=lambda p, _f: _open_file_nofollow(
                    Path(p), root=root_resolved, disallow_symlink=True
                ),
            ) as fh:
                st = os.fstat(fh.fileno())
                if not stat.S_ISREG(st.st_mode):
                    continue
                if st.st_size > max_read_bytes:
                    errors.append(
                        f"Leak-Guard (B5): tracked file exceeds {max_read_bytes} byte scan limit ({st.st_size} bytes): `{rel_posix}`."
                    )
                    continue
                data = fh.read(max_read_bytes + 1)
                if len(data) > max_read_bytes:
                    errors.append(
                        f"Leak-Guard (B5): tracked file grew past {max_read_bytes} byte scan limit during read: `{rel_posix}`."
                    )
                    continue
        except OSError as exc:
            errors.append(
                f"Leak-Guard (B5): unable to read tracked file `{rel_posix}` ({exc})."
            )
            continue
        has_nul = b"\x00" in data
        if has_nul:
            is_binary = True
        elif data.isascii():
            is_binary = False
        else:
            try:
                data.decode("utf-8")
                is_binary = False
            except UnicodeDecodeError:
                is_binary = True

        is_cleanroom = rel_posix.startswith(LEAK_GUARD_CLEANROOM_PREFIX)
        if is_cleanroom:
            if is_binary:
                errors.append(f"Leak-Guard (B5): binary file forbidden in cleanroom stubs: `{rel_posix}`.")
            if len(data) >= LEAK_GUARD_CLEANROOM_MAX_BYTES:
                errors.append(
                    f"Leak-Guard (B5): cleanroom stub exceeds 16 KiB limit ({len(data)} bytes, must be < 16384): `{rel_posix}`."
                )
            if ACPI_TABLE_TEXT_RE.search(data):
                errors.append(
                    f"Leak-Guard (B5): ACPI `DSDT`/`SSDT` token forbidden in cleanroom stubs: `{rel_posix}`."
                )
        outer_meta_budget = [0]
        validated_png_offsets: set[int] = set()
        if (
            is_binary
            and len(data) >= LEAK_GUARD_MAX_BINARY_BYTES
            and rel_posix not in LEAK_GUARD_ALLOWED_DESIGN_ASSETS
        ):
            if not rel_posix.startswith(LEAK_GUARD_ALLOWED_BINARY_DIRS):
                errors.append(
                    f"Leak-Guard (B5): binary blob >= 64 KiB ({len(data)} bytes) outside allowed directories: `{rel_posix}`."
                )
            elif suffix not in LEAK_GUARD_ALLOWED_IMAGE_EXTENSIONS or not _has_valid_image_magic(
                suffix,
                data,
                check_acpi=False,
                metadata_budget=outer_meta_budget,
                validated_png_offsets=validated_png_offsets,
            ):
                errors.append(
                    f"Leak-Guard (B5): binary blob >= 64 KiB ({len(data)} bytes) in allowed directory lacks allowlisted image extension/magic bytes: `{rel_posix}`."
                )

        if is_binary:
            acpi_sig = _find_acpi_binary_signature(data)
            if acpi_sig is not None:
                errors.append(
                    f"Leak-Guard (B5): ACPI `{acpi_sig}` binary table header detected: `{rel_posix}`."
                )
            png_sig = b"\x89PNG\r\n\x1a\n"
            png_pos = data.find(png_sig, 0)
            if png_pos != -1:
                png_meta_budget = outer_meta_budget
                while png_pos != -1:
                    if png_pos not in validated_png_offsets:
                        png_meta_err = _scan_png_compressed_metadata_for_leaks(
                            data,
                            metadata_budget=png_meta_budget,
                            start_offset=png_pos,
                        )
                        if png_meta_err is not None:
                            errors.append(f"Leak-Guard (B5): {png_meta_err}: `{rel_posix}`.")
                            break
                    png_pos = data.find(png_sig, png_pos + len(png_sig))

        # Strip NUL bytes, ASCII-lowercase, and strip IASL /* ... */ and // comments (string-aware).
        asl_raw, asl_stripped = _normalize_asl_bytes(data, has_nul=has_nul)
        if _has_asl_definition_block(asl_raw, asl_stripped):
            errors.append(
                f"Leak-Guard (B5): ASL `DefinitionBlock` signature detected: `{rel_posix}`."
            )

        if not is_cleanroom and _has_asl_operation_region_ec(asl_raw, asl_stripped):
            errors.append(
                f"Leak-Guard (B5): ASL EmbeddedControl OperationRegion forbidden outside `{LEAK_GUARD_CLEANROOM_PREFIX}`: `{rel_posix}`."
            )

    return errors


def _is_regular_repo_file(path: Path, repo_root: Path) -> bool:
    """Return True iff `path` is a regular file under `repo_root` with no symlink components."""
    try:
        fd = _open_file_nofollow(path, root=repo_root, disallow_symlink=True)
    except OSError:
        return False
    try:
        return stat.S_ISREG(os.fstat(fd).st_mode)
    finally:
        try:
            os.close(fd)
        except OSError:
            pass


def _read_utf8_text(
    path: Path,
    rel: str,
    errors: list[str],
    *,
    repo_root: Path | None = None,
) -> str | None:
    """Read a UTF-8 text file without following symlinks, appending a diagnostic error on failure."""
    try:
        return _read_text_bounded(path, disallow_symlink=True, root=repo_root)
    except (OSError, UnicodeDecodeError) as exc:
        errors.append(f"Failed to read UTF-8 text `{rel}`: {exc}")
        return None


def check_repo_consistency(
    repo_root: Path,
    *,
    mode: str = "design",
    target_release: str | None = None,
    trust_anchors_path: Path | None = None,
    expected_revision: str | None = None,
    pqc_verifier_bin: Path | None = None,
    candidate_manifest_path: Path | None = None,
    artifacts_dir: Path | None = None,
    release_version: str | None = None,
    evidence_dir: Path | None = None,
    min_trust_floor_epoch: int | None = None,
    trust_floor_file: Path | None = None,
    require_external_trust_floor: bool = False,
    enforce_suite_policy: bool = False,
    suite_policy_path: Path | None = None,
    require_payload_coverage: bool = False,
) -> list[str]:
    errors: list[str] = []

    if mode not in ("design", "rc-gate", "release-gate"):
        return [f"Unsupported mode `{mode}` (expected `design`, `rc-gate`, or `release-gate`)."]
    if mode == "design" and target_release is not None:
        return ["`target_release` is only valid when `mode` is `rc-gate` or `release-gate`."]

    # 0. Mandatory architecture & migration files MUST exist
    missing_files = [rel for rel in MANDATORY_FILES if not _is_regular_repo_file(repo_root / rel, repo_root)]
    if missing_files:
        for rel in missing_files:
            errors.append(f"Missing mandatory architecture/migration document: {rel}")
        return errors

    plan_path = repo_root / PLAN_REL
    plan_text = _read_utf8_text(plan_path, PLAN_REL, errors, repo_root=repo_root)
    if plan_text is not None:
        errors.extend(check_dod_arithmetic(plan_text))
    v11_architecture_docs = (
        "docs/rust/execution/decisions/ADR-15a-clock-boot-id-and-execution-ports.md",
        "docs/rust/execution/decisions/ADR-15b-sim-runtime-numerics-and-world-snapshot.md",
        "docs/rust/execution/decisions/ADR-16-kernel-deadman-switch-and-os-isolation.md",
        "docs/architecture/PHASE_0B_FEASIBILITY_REPORT.md",
    )
    v11_texts: dict[str, str] = {}
    for extra_rel in v11_architecture_docs:
        extra_path = repo_root / extra_rel
        if not _is_regular_repo_file(extra_path, repo_root):
            errors.append(f"Missing required v1.1 architecture doc: `{extra_rel}`.")
        else:
            extra_text = _read_utf8_text(extra_path, extra_rel, errors, repo_root=repo_root)
            if extra_text is not None:
                v11_texts[extra_rel] = extra_text
                for phrase in FORBIDDEN_CONTRADICTION_PHRASES:
                    if phrase in extra_text:
                        errors.append(f"{extra_rel} contains forbidden contradiction phrase: {phrase!r}")

    # 1. Check WriteState completeness & transition closure
    if plan_text is not None:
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

    # 2. Parse authoritative contracts (C01..C13) & roadmap gates (G-*)
    contracts_text = _read_utf8_text(repo_root / CONTRACTS_REL, CONTRACTS_REL, errors, repo_root=repo_root)
    roadmap_text = _read_utf8_text(repo_root / ROADMAP_REL, ROADMAP_REL, errors, repo_root=repo_root)
    valid_contracts: set[str] = set()
    valid_gates: set[str] = set()
    if contracts_text is not None:
        valid_contracts = parse_contract_ids(contracts_text)
        dup_contracts = find_duplicate_contract_ids(contracts_text)
        if dup_contracts:
            errors.append(
                f"{CONTRACTS_REL}: duplicate contract heading(s): {', '.join(dup_contracts)}."
            )
        if len(valid_contracts) < 13:
            errors.append(f"{CONTRACTS_REL}: expected >= 13 contracts (C01..C13), found {len(valid_contracts)}.")
    if roadmap_text is not None:
        valid_gates = parse_roadmap_gates(roadmap_text)
        dup_gates = find_duplicate_roadmap_gates(roadmap_text)
        if dup_gates:
            errors.append(
                f"{ROADMAP_REL}: duplicate roadmap gate heading(s): {', '.join(dup_gates)}."
            )
        if len(valid_gates) < 20:
            errors.append(f"{ROADMAP_REL}: expected >= 20 gate headings, found {len(valid_gates)}.")

    # 3. Validate REQUIREMENTS_TRACEABILITY.toml graph
    toml_data: dict | None = None
    traceability_text = _read_utf8_text(repo_root / TRACEABILITY_REL, TRACEABILITY_REL, errors, repo_root=repo_root)
    if traceability_text is not None:
        try:
            toml_data = tomllib.loads(traceability_text)
        except Exception as exc:  # noqa: BLE001
            errors.append(f"Failed to parse {TRACEABILITY_REL}: {exc}")

    if toml_data is not None:
        if contracts_text is not None and roadmap_text is not None:
            errors.extend(check_traceability_graph(toml_data, valid_contracts, valid_gates))
        if mode in ("design", "rc-gate"):
            reqs = toml_data.get("requirement")
            has_evidence_refs = False
            if isinstance(reqs, list):
                for req in reqs:
                    if not isinstance(req, dict):
                        continue
                    if req.get("evidence_status") == "verified" or req.get("status") == "verified":
                        has_evidence_refs = True
                        break
                    ev_list = req.get("evidence")
                    if isinstance(ev_list, list):
                        for item in ev_list:
                            if not isinstance(item, str):
                                continue
                            item_s = item.strip()
                            if item_s.startswith("evidence:") or _extract_signed_evidence_rel(item_s) is not None:
                                has_evidence_refs = True
                                break
                    if has_evidence_refs:
                        break
            resolved_ta: Path | None = None
            if trust_anchors_path is not None:
                resolved_ta = trust_anchors_path
            else:
                ta_candidate = repo_root / TRUST_ANCHORS_REL
                if not (ta_candidate.exists() or ta_candidate.is_symlink()):
                    if has_evidence_refs:
                        errors.append(
                            f"Design evidence check: missing trust anchors `{TRUST_ANCHORS_REL}` required to verify referenced evidence."
                        )
                else:
                    resolved_ta = _resolve_in_repo_trust_anchors(repo_root)
                    if resolved_ta is None:
                        errors.append(
                            f"Design evidence check: trust anchors `{TRUST_ANCHORS_REL}` does not resolve inside repo root."
                        )
            branch_ext_floor: int | None = None
            branch_floor_errs: list[str] = []
            if mode == "rc-gate" or _has_external_trust_floor_config(
                min_trust_floor_epoch,
                trust_floor_file,
                require_external_trust_floor=require_external_trust_floor,
            ):
                branch_ext_floor, branch_floor_errs = _resolve_external_trust_floor(
                    min_trust_floor_epoch,
                    trust_floor_file,
                    require_external_trust_floor=require_external_trust_floor,
                )
                if branch_floor_errs:
                    errors.extend(f"Design evidence check: {e}" for e in branch_floor_errs)
                elif (branch_ext_floor is not None or require_external_trust_floor) and resolved_ta is None:
                    errors.append(
                        f"Design evidence check: missing trust anchors `{TRUST_ANCHORS_REL}` required to enforce external trust floor."
                    )
            if resolved_ta is not None and not branch_floor_errs:
                design_anchors, design_anchor_errs = _load_trust_anchors(
                    resolved_ta,
                    min_trust_floor_epoch=branch_ext_floor,
                    disallow_symlink=True,
                    root=(repo_root if trust_anchors_path is None else resolved_ta.parent.resolve()),
                )
                if design_anchor_errs:
                    errors.extend(f"Design evidence check: {e}" for e in design_anchor_errs)
                else:
                    max_rank = max(RELEASE_ORDER.values())
                    design_sha_cache: dict[Path, str] = {}
                    rc_git_cache: dict[object, object] = {}
                    if isinstance(reqs, list):
                        for req in reqs:
                            if not isinstance(req, dict):
                                continue
                            req_id = req.get("id", "<unknown>")
                            req_rel = req.get("release")
                            if not isinstance(req_rel, str) or req_rel not in RELEASE_ORDER:
                                continue
                            req_is_verified = (
                                req.get("status") == "verified"
                                or req.get("evidence_status") == "verified"
                            )
                            evidence = req.get("evidence")
                            if not isinstance(evidence, list) or not evidence:
                                if req_is_verified:
                                    errors.append(
                                        f"Design evidence check `{req_id}`: verified requirement must declare a non-empty `evidence` list."
                                    )
                                continue
                            for item in evidence:
                                if not isinstance(item, str) or not item.strip():
                                    if req_is_verified:
                                        errors.append(
                                            f"Design evidence check `{req_id}`: evidence entries must be non-empty strings."
                                        )
                                    continue
                                item_stripped = item.strip()
                                ev_rel = _extract_signed_evidence_rel(item_stripped)
                                if ev_rel is None:
                                    if req_is_verified or item_stripped.startswith("evidence:"):
                                        raw_ev = (
                                            item_stripped[len("evidence:") :].strip()
                                            if item_stripped.startswith("evidence:")
                                            else item_stripped
                                        )
                                        errors.append(
                                            f"Design evidence check `{req_id}` (`{raw_ev}`): evidence path must end with `.evidence.json` and resolve inside repo root."
                                        )
                                    continue
                                is_rc_gate = mode == "rc-gate"
                                rc_has_git = is_rc_gate and (repo_root / ".git").exists()
                                errors.extend(
                                    _verify_signed_evidence_record(
                                        req_id=req_id,
                                        req_rank=RELEASE_ORDER[req_rel],
                                        target_release=req_rel,
                                        target_rank=max_rank,
                                        evidence_rel=ev_rel,
                                        repo_root=repo_root,
                                        anchors=design_anchors,
                                        expected_revision=expected_revision if is_rc_gate else None,
                                        has_git=rc_has_git,
                                        git_cache=rc_git_cache,
                                        artifact_sha_cache=design_sha_cache,
                                        pqc_verifier_bin=pqc_verifier_bin,
                                        verify_revision=is_rc_gate,
                                        verify_signature=is_rc_gate,
                                        prefix_label=(
                                            "RC-gate evidence check"
                                            if is_rc_gate
                                            else "Design evidence check"
                                        ),
                                        evidence_dir=evidence_dir,
                                    )
                                )

    # 4. Verify all gate IDs referenced in Master Plan, Migration Plan & v1.1 ADRs/Feasibility exist in FINAL_ROADMAP.md
    migration_text = _read_utf8_text(repo_root / MIGRATION_REL, MIGRATION_REL, errors, repo_root=repo_root)
    if roadmap_text is not None:
        if plan_text is not None:
            errors.extend(_check_gate_references_text(plan_text, valid_gates, PLAN_REL))
        if migration_text is not None:
            errors.extend(_check_gate_references_text(migration_text, valid_gates, MIGRATION_REL))
        for v11_rel, v11_text in v11_texts.items():
            errors.extend(_check_gate_references_text(v11_text, valid_gates, v11_rel))

    # 5. Check live D-Bus method/signal parity across Master Plan, M16 plan, and Migration Plan
    dbus_rel = "crates/ucc-dbus/src/interface.rs"
    dbus_path = repo_root / dbus_rel
    if not os.path.lexists(dbus_path):
        errors.append(f"Missing {dbus_rel} required for live D-Bus parity check.")
    else:
        dbus = None
        dbus_text = _read_utf8_text(dbus_path, dbus_rel, errors, repo_root=repo_root)
        if dbus_text is not None:
            try:
                dbus = badge_stats.parse_dbus_interface(dbus_text)
            except ValueError as exc:
                errors.append(f"Failed to parse {dbus_rel}: {exc}")

        if dbus is not None:
            expected_dbus = f"{dbus.methods} D-Bus методов + {dbus.signals} сигналов"
            if plan_text is not None and re.search(rf"(?<!\d){re.escape(expected_dbus)}", plan_text) is None:
                errors.append(f"Master Plan missing exact live D-Bus count `{expected_dbus}`.")

            m16_text = _read_utf8_text(repo_root / M16_REL, M16_REL, errors, repo_root=repo_root)
            expected_m16_dbus = f"{dbus.methods} D-Bus/IPC методов и {dbus.signals} сигналов"
            if m16_text is not None and re.search(rf"(?<!\d){re.escape(expected_m16_dbus)}", m16_text) is None:
                errors.append(f"{M16_REL} out of sync with live D-Bus count ({dbus.methods}/{dbus.signals}).")

            if migration_text is not None and re.search(rf"(?<!\d){re.escape(expected_dbus)}", migration_text) is None:
                errors.append(f"{MIGRATION_REL} missing exact live D-Bus count `{expected_dbus}`.")

    # 6. Check dynamic VERSIONED_MANIFESTS count parity in AGENTS.md, Master Plan & Migration Plan
    agents_read_attempted = False
    agents_text: str | None = None
    xtask_path = repo_root / XTASK_MAIN_REL
    if not os.path.lexists(xtask_path):
        errors.append(f"Missing {XTASK_MAIN_REL} required for VERSIONED_MANIFESTS parity check.")
    else:
        manifest_count = None
        xtask_text = _read_utf8_text(xtask_path, XTASK_MAIN_REL, errors, repo_root=repo_root)
        if xtask_text is not None:
            try:
                manifest_count = parse_versioned_manifests_count(xtask_text)
            except ValueError as exc:
                errors.append(str(exc))

        if manifest_count is not None:
            agents_read_attempted = True
            agents_text = _read_utf8_text(repo_root / AGENTS_REL, AGENTS_REL, errors, repo_root=repo_root)
            expected_agents = f"syncs all {manifest_count} manifests"
            if agents_text is not None and expected_agents not in agents_text:
                errors.append(
                    f"AGENTS.md missing `{expected_agents}` (live VERSIONED_MANIFESTS count: {manifest_count})."
                )
            if plan_text is not None and (
                re.search(rf"(?<!\d){re.escape(f'{manifest_count} версионируемых манифестов')}", plan_text) is None
                and re.search(rf"(?<!\d){re.escape(f'{manifest_count} манифестов')}", plan_text) is None
            ):
                errors.append(
                    f"Master Plan missing `{manifest_count} манифестов` reference (live VERSIONED_MANIFESTS count: {manifest_count})."
                )
            if migration_text is not None and (
                re.search(rf"(?<!\d){re.escape(f'{manifest_count} версионируемых манифестов')}", migration_text) is None
                and re.search(rf"(?<!\d){re.escape(f'{manifest_count} манифестов')}", migration_text) is None
                and re.search(rf"(?<!\d){re.escape(f'`{manifest_count}` манифестов')}", migration_text) is None
            ):
                errors.append(
                    f"{MIGRATION_REL} missing `{manifest_count} манифестов` reference (live VERSIONED_MANIFESTS count: {manifest_count})."
                )

    # 7. Check zero stale references to old versioned filename
    old_plan_path = repo_root / "docs/architecture" / OLD_PLAN_NAME
    if old_plan_path.exists() or old_plan_path.is_symlink():
        errors.append(f"Old versioned plan file still exists: docs/architecture/{OLD_PLAN_NAME}")

    cached_scan_texts: dict[str, str | None] = {MIGRATION_REL: migration_text}
    if agents_read_attempted:
        cached_scan_texts[AGENTS_REL] = agents_text

    scan_rels = (
        "README.md",
        "README.ru.md",
        AGENTS_REL,
        "docs/ARCHITECTURE.md",
        "docs/AI_AGENT_GUIDE.md",
        MIGRATION_REL,
    )
    for rel in scan_rels:
        if rel in cached_scan_texts:
            scan_text = cached_scan_texts[rel]
        else:
            path = repo_root / rel
            if not os.path.lexists(path):
                continue
            scan_text = _read_utf8_text(path, rel, errors, repo_root=repo_root)
        if scan_text is not None and OLD_PLAN_NAME in scan_text:
            errors.append(f"Stale reference to `{OLD_PLAN_NAME}` in {Path(rel)}")

    # 8. Firmware/AML Leak-Guard (B5 / C07) over git-tracked files
    errors.extend(check_firmware_leak_guard(repo_root))

    # 9. Optional release evidence promotion gate (strictly separated from design check)
    if mode == "release-gate":
        if not target_release:
            errors.append("`--target-release` is required when `--mode release-gate` is selected.")
        elif toml_data is not None:
            errors.extend(
                check_release_evidence_gate(
                    toml_data,
                    target_release,
                    repo_root=repo_root,
                    trust_anchors_path=trust_anchors_path,
                    expected_revision=expected_revision,
                    pqc_verifier_bin=pqc_verifier_bin,
                    evidence_dir=evidence_dir,
                    min_trust_floor_epoch=min_trust_floor_epoch,
                    trust_floor_file=trust_floor_file,
                    require_external_trust_floor=require_external_trust_floor,
                )
            )

    # 10. Optional immutable candidate manifest verification (A4-RC-001)
    if candidate_manifest_path is not None:
        errors.extend(
            check_candidate_manifest(
                repo_root,
                candidate_manifest_path,
                artifacts_dir=artifacts_dir,
                release_version=release_version,
                target_release=target_release,
                expected_revision=expected_revision,
                verify_bin=pqc_verifier_bin,
                trust_anchors_path=trust_anchors_path,
                gate_mode=mode,
                evidence_dir=evidence_dir,
                min_trust_floor_epoch=min_trust_floor_epoch,
                trust_floor_file=trust_floor_file,
                require_external_trust_floor=require_external_trust_floor,
                enforce_suite_policy=enforce_suite_policy,
                suite_policy_path=suite_policy_path,
                require_payload_coverage=require_payload_coverage,
            )
        )

    return errors


SEMVER_RELEASE_RE = re.compile(
    r"\Av?(?P<major>0|[1-9][0-9]*)\.(?P<minor>0|[1-9][0-9]*)\.(?P<patch>0|[1-9][0-9]*)"
    r"(?:-(?P<prerelease>(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
    r"(?:\.(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*))*))?"
    r"(?:\+(?P<build>[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?\Z"
)


def resolve_release_gate_routing(version: str) -> tuple[str, str | None, bool]:
    """Resolve `(mode, target_release, is_prerelease)` from a release version or tag.

    Prerelease versions `>= 1.2.0-rc.*` (prerelease with `major >= 2` or
    `major == 1 and minor >= 2`) route to `rc-gate` (never `design`) so RC staging
    enforces design invariants, candidate-manifest revision/suite-report binding,
    and strict cryptographic verification of any provided evidence_refs. Final GA
    versions (`>= 1.2.0`) strictly require `release-gate` for their target release
    line (`1.2.0`, `1.3.0`, or `2.0.0`).
    """
    m = SEMVER_RELEASE_RE.match(version.strip())
    if not m:
        raise ValueError(f"invalid semantic release version: {version!r}")
    major = int(m.group("major"))
    minor = int(m.group("minor"))
    is_prerelease = m.group("prerelease") is not None
    if is_prerelease:
        if major >= 2:
            return ("rc-gate", "2.0.0", True)
        if major == 1 and minor >= 3:
            return ("rc-gate", "1.3.0", True)
        if major == 1 and minor >= 2:
            return ("rc-gate", "1.2.0", True)
        return ("design", None, True)
    if major >= 2:
        return ("release-gate", "2.0.0", False)
    if major == 1 and minor >= 3:
        return ("release-gate", "1.3.0", False)
    if major == 1 and minor >= 2:
        return ("release-gate", "1.2.0", False)
    return ("design", None, False)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Verify architecture docs consistency (K-1 design check) or real release evidence gate."
    )
    parser.add_argument("--repo-root", default=str(SCRIPT_DIR.parent))
    parser.add_argument(
        "--mode",
        choices=("design", "rc-gate", "release-gate", "auto"),
        default="design",
        help="Check mode: `design` verifies architectural consistency; `rc-gate` enforces RC invariants & candidate manifest; `release-gate` enforces signed/SHA release evidence; `auto` routes by --release-version.",
    )
    parser.add_argument(
        "--target-release",
        choices=tuple(sorted(RELEASE_ORDER.keys())),
        default=None,
        help="Target release for `--mode release-gate` (e.g. 1.2.0, 1.3.0, or 2.0.0).",
    )
    parser.add_argument(
        "--release-version",
        default=None,
        help="Semantic release version or tag for `--mode auto` (e.g. 1.2.0-rc.1 or 1.2.0).",
    )
    parser.add_argument(
        "--trust-anchors",
        default=None,
        help="Optional path to hybrid ML-DSA-87 + Ed25519 trust_anchors.json (schema_version=3) for `--mode release-gate`.",
    )
    parser.add_argument(
        "--expected-revision",
        default=None,
        help="Optional expected 40-hex Git commit SHA for `--mode release-gate`.",
    )
    parser.add_argument(
        "--pqc-verifier",
        default=None,
        help="Optional path to `ucc-e6-verify` binary for hybrid ML-DSA-87 + Ed25519 verification.",
    )
    parser.add_argument(
        "--candidate-manifest",
        default=None,
        help="Optional path to immutable candidate-manifest.json (schema_version=1) for release-gate/auto verification.",
    )
    parser.add_argument(
        "--artifacts-dir",
        default=None,
        help="Optional directory containing built candidate artifacts referenced by --candidate-manifest.",
    )
    parser.add_argument(
        "--evidence-dir",
        default=None,
        help="Optional out-of-band directory containing `evidence/*.evidence.json` (or `*.evidence.json`) records outside the Git commit tree.",
    )
    parser.add_argument(
        "--min-trust-floor-epoch",
        type=int,
        default=None,
        help="External monotone minimum trust floor epoch (UCC-20); rejects checkouts with lower registry_epoch or trust_floor_epoch.",
    )
    parser.add_argument(
        "--trust-floor-file",
        default=None,
        help="Optional path to external durable trust floor file (JSON with `trust_floor_epoch` or plain integer) (UCC-20).",
    )
    parser.add_argument(
        "--require-external-trust-floor",
        action="store_true",
        help="Fail closed if no external monotone trust floor is supplied via CLI or environment (UCC-20).",
    )
    parser.add_argument(
        "--enforce-suite-policy",
        action="store_true",
        help="Enforce independent mandatory test suite matrix, approved skip policy, and suite_report source_tree_sha binding (UCC-16).",
    )
    parser.add_argument(
        "--suite-policy",
        default=None,
        help="Optional JSON file overriding the independent mandatory test suite & skip policy (UCC-16).",
    )
    parser.add_argument(
        "--require-payload-coverage",
        action="store_true",
        help="Require every promoted payload artifact in candidate manifest to be covered by a verified E6 evidence or reused_component attestation on GA (UCC-19).",
    )
    args = parser.parse_args(argv)
    if args.artifacts_dir is not None and args.candidate_manifest is None:
        parser.error("--artifacts-dir requires --candidate-manifest")
    if args.enforce_suite_policy and args.candidate_manifest is None:
        parser.error("--enforce-suite-policy requires --candidate-manifest")
    if args.suite_policy is not None and args.candidate_manifest is None:
        parser.error("--suite-policy requires --candidate-manifest")
    if args.require_payload_coverage and args.candidate_manifest is None:
        parser.error("--require-payload-coverage requires --candidate-manifest")
    if args.mode == "design":
        if args.target_release is not None:
            parser.error("--target-release is only valid with --mode rc-gate or --mode release-gate")
        if args.release_version is not None:
            parser.error("--release-version is only valid with --mode auto")
        if args.trust_anchors is not None:
            parser.error("--trust-anchors is not valid with --mode design")
        if args.expected_revision is not None:
            parser.error("--expected-revision is not valid with --mode design")
        if args.pqc_verifier is not None:
            parser.error("--pqc-verifier is not valid with --mode design")
        if args.candidate_manifest is not None:
            parser.error("--candidate-manifest is only valid with --mode rc-gate, --mode release-gate, or --mode auto")
        if args.evidence_dir is not None:
            parser.error("--evidence-dir is not valid with --mode design")
        effective_mode = "design"
        effective_target = None
        is_prerelease = False
    elif args.mode == "rc-gate":
        if args.release_version is not None:
            parser.error("--release-version is only valid with --mode auto")
        if args.target_release and not args.candidate_manifest:
            parser.error("--target-release with --mode rc-gate requires --candidate-manifest")
        effective_mode = "rc-gate"
        effective_target = args.target_release
        is_prerelease = True
    elif args.mode == "release-gate":
        if args.release_version is not None:
            parser.error("--release-version is only valid with --mode auto")
        if not args.target_release and not args.candidate_manifest:
            parser.error("--target-release is required with --mode release-gate")
        effective_mode = "release-gate"
        effective_target = args.target_release
        is_prerelease = False
    else:
        if args.target_release is not None:
            parser.error("--target-release cannot be combined with --mode auto")
        if not args.release_version:
            parser.error("--release-version is required with --mode auto")
        try:
            effective_mode, effective_target, is_prerelease = resolve_release_gate_routing(
                args.release_version
            )
        except ValueError as exc:
            print(f"error: {exc}", file=sys.stderr)
            return 1

    for opt_name, opt_val in (
        ("--repo-root", args.repo_root),
        ("--trust-anchors", args.trust_anchors),
        ("--pqc-verifier", args.pqc_verifier),
        ("--candidate-manifest", args.candidate_manifest),
        ("--artifacts-dir", args.artifacts_dir),
        ("--evidence-dir", args.evidence_dir),
        ("--trust-floor-file", args.trust_floor_file),
        ("--suite-policy", args.suite_policy),
    ):
        if opt_val is not None:
            if "\x00" in opt_val:
                parser.error(f"{opt_name} must not contain NUL bytes")
            if not opt_val.strip():
                parser.error(f"{opt_name} must be a non-empty path")
    if args.min_trust_floor_epoch is not None and args.min_trust_floor_epoch < 1:
        parser.error("--min-trust-floor-epoch must be an integer >= 1")
    if args.expected_revision is not None and not HEX_40_RE.match(args.expected_revision):
        parser.error("--expected-revision must be a 40-character lowercase hex Git commit SHA")

    repo_root_resolved = Path(args.repo_root).resolve()
    if args.trust_anchors is not None:
        raw_ta = Path(args.trust_anchors)
        if raw_ta.is_symlink() or not raw_ta.is_file():
            print(
                f"error: --trust-anchors must be an existing non-symlink file: {args.trust_anchors}",
                file=sys.stderr,
            )
            return 1
        ta_resolved = raw_ta.resolve()
    else:
        ta_resolved = None
    if args.pqc_verifier is not None:
        raw_pqc = Path(args.pqc_verifier)
        if raw_pqc.is_symlink() or not raw_pqc.is_file():
            print(
                f"error: --pqc-verifier must be an existing non-symlink file: {args.pqc_verifier}",
                file=sys.stderr,
            )
            return 1
        pqc_resolved = raw_pqc.resolve()
    else:
        pqc_resolved = None
    if args.candidate_manifest is not None:
        raw_cm = Path(args.candidate_manifest)
        if raw_cm.is_symlink() or not raw_cm.is_file():
            print(
                f"error: --candidate-manifest must be an existing non-symlink file: {args.candidate_manifest}",
                file=sys.stderr,
            )
            return 1
        cm_resolved = raw_cm.resolve()
    else:
        cm_resolved = None
    if args.artifacts_dir is not None:
        raw_art_dir = Path(args.artifacts_dir)
        if raw_art_dir.is_symlink() or not raw_art_dir.is_dir():
            print(
                f"error: --artifacts-dir must be an existing non-symlink directory: {args.artifacts_dir}",
                file=sys.stderr,
            )
            return 1
        art_dir_resolved = raw_art_dir.resolve()
    else:
        art_dir_resolved = None
    if args.evidence_dir is not None:
        raw_ev_dir = Path(args.evidence_dir)
        if raw_ev_dir.is_symlink() or not raw_ev_dir.is_dir():
            print(
                f"error: --evidence-dir must be an existing non-symlink directory: {args.evidence_dir}",
                file=sys.stderr,
            )
            return 1
        ev_dir_resolved = raw_ev_dir.resolve()
    else:
        ev_dir_resolved = None
    tf_file_resolved = Path(args.trust_floor_file) if args.trust_floor_file is not None else None
    sp_file_resolved = Path(args.suite_policy) if args.suite_policy is not None else None
    norm_release_version = (
        args.release_version.strip().lstrip("v") if args.release_version is not None else None
    )

    if effective_mode == "release-gate" and effective_target is None and cm_resolved is not None:
        errors = check_candidate_manifest(
            repo_root_resolved,
            cm_resolved,
            artifacts_dir=art_dir_resolved,
            release_version=norm_release_version,
            expected_revision=args.expected_revision,
            verify_bin=pqc_resolved,
            trust_anchors_path=ta_resolved,
            gate_mode="release-gate",
            evidence_dir=ev_dir_resolved,
            min_trust_floor_epoch=args.min_trust_floor_epoch,
            trust_floor_file=tf_file_resolved,
            require_external_trust_floor=args.require_external_trust_floor,
            enforce_suite_policy=args.enforce_suite_policy,
            suite_policy_path=sp_file_resolved,
            require_payload_coverage=args.require_payload_coverage,
        )
    else:
        errors = check_repo_consistency(
            repo_root_resolved,
            mode=effective_mode,
            target_release=effective_target,
            trust_anchors_path=ta_resolved,
            expected_revision=args.expected_revision,
            pqc_verifier_bin=pqc_resolved,
            candidate_manifest_path=cm_resolved,
            artifacts_dir=art_dir_resolved,
            release_version=norm_release_version,
            evidence_dir=ev_dir_resolved,
            min_trust_floor_epoch=args.min_trust_floor_epoch,
            trust_floor_file=tf_file_resolved,
            require_external_trust_floor=args.require_external_trust_floor,
            enforce_suite_policy=args.enforce_suite_policy,
            suite_policy_path=sp_file_resolved,
            require_payload_coverage=args.require_payload_coverage,
        )
    if errors:
        for err in errors:
            print(
                f"error: {err}".encode("utf-8", errors="backslashreplace").decode("utf-8"),
                file=sys.stderr,
            )
        return 1
    if effective_mode == "release-gate" and effective_target is None and cm_resolved is not None:
        print(f"Candidate manifest gate ({cm_resolved.name}): PASS")
    elif effective_mode == "release-gate":
        print(f"Release evidence gate ({effective_target}): PASS")
    elif effective_mode == "rc-gate":
        if args.release_version is not None:
            print(
                f"RC gate ({effective_target or 'rc'}, prerelease staging for {args.release_version}): PASS"
            )
        else:
            print(f"RC gate ({effective_target or 'candidate'}): PASS")
    elif is_prerelease:
        print(
            f"Architecture docs consistency check (K-1 design, prerelease staging for {args.release_version}): OK"
        )
    else:
        print("Architecture docs consistency check (K-1 design): OK")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
