#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Automated consistency checker (K-1) & release evidence gate for UCC architecture docs."""

from __future__ import annotations

import argparse
from pathlib import Path
import re
import subprocess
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
CONTRACTS_REL = "docs/architecture/ARCHITECTURE_CONTRACTS.md"
ROADMAP_REL = "docs/architecture/FINAL_ROADMAP.md"
AUDIT_REGISTRY_REL = "docs/architecture/CONSISTENCY_AUDIT_REGISTRY.md"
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

RELEASE_ORDER = {"1.2.0": 1, "2.0.0": 2}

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

# Evidence strings that are planning docs or placeholders, NOT verifiable release evidence.
FAKE_OR_DOC_ONLY_EVIDENCE_MARKERS = (
    "FINAL_ROADMAP.md",
    "UCC_V1_1_TO_V2_0_MASTER_PLAN.md",
    "ARCHITECTURE_CONTRACTS.md",
    "FEASIBILITY_AND_PROOF_MATRIX.md",
    "TARGET_ARCHITECTURE.md",
    "TECHNOLOGY_DECISIONS.md",
    "TODO",
    "TBD",
    "placeholder",
    "fake",
    "dummy",
    "N/A",
)

HEX_SHA_RE = re.compile(r"\b[0-9a-f]{40}\b|sha256:[0-9a-f]{64}", flags=re.IGNORECASE)

# Firmware/AML Leak-Guard (B5) policy constants
LEAK_GUARD_FORBIDDEN_EXTENSIONS: frozenset[str] = frozenset(
    {".rom", ".bin", ".dsl", ".aml", ".dat"}
)
LEAK_GUARD_MAX_BINARY_BYTES = 64 * 1024  # 64 KiB
LEAK_GUARD_ALLOWED_BINARY_DIRS: tuple[str, ...] = (
    "screenshots/",
    "docs/screenshots/",
    "packaging/",
    "assets/",
    "icons/",
)
LEAK_GUARD_ALLOWED_IMAGE_EXTENSIONS: frozenset[str] = frozenset(
    {".png", ".jpg", ".jpeg", ".webp", ".ico", ".icns"}
)
LEAK_GUARD_CLEANROOM_PREFIX = "tools/cleanroom-stubs/"
LEAK_GUARD_CLEANROOM_MAX_BYTES = 16 * 1024  # strict < 16 KiB
DEFINITION_BLOCK_RE = re.compile(rb"\bDefinitionBlock\s*\(", re.IGNORECASE)
ACPI_TABLE_TEXT_RE = re.compile(rb"\b(?:DSDT|SSDT)\b", re.IGNORECASE)
ACPI_TABLE_SIGNATURES: tuple[bytes, ...] = (b"DSDT", b"SSDT")


def parse_contract_ids(contracts_text: str) -> set[str]:
    return set(re.findall(r"^##\s+(C\d{2})\b", contracts_text, flags=re.MULTILINE))


def parse_roadmap_gates(roadmap_text: str) -> set[str]:
    return set(re.findall(r"^##\s+(G-[A-Z0-9-]+)\s*$", roadmap_text, flags=re.MULTILINE))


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
        is_writestate_line = any(
            re.search(rf"\b{re.escape(v)}\b", line) for v in declared_writestate
        ) and bool(re.search(r"(?:→|->)\s*`?[A-Z][A-Za-z0-9_]*", line))

        if not (is_explicit_transition or is_writestate_line):
            continue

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

    for phrase in FORBIDDEN_CONTRADICTION_PHRASES:
        if phrase in plan_text:
            errors.append(
                f"Forbidden contradictory phrase detected in Master Plan (`{phrase}`)."
            )

    if "BLOCKED" not in plan_text:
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
        if not req_id or not isinstance(req_id, str):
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

    # 2. Check fields, contract refs, gate refs, dependency existence & cross-release ordering
    for req_id, req in by_id.items():
        release = req.get("release")
        if release not in RELEASE_ORDER:
            errors.append(f"{TRACEABILITY_REL}: `{req_id}` has unsupported release `{release}`.")

        gate = req.get("gate")
        if not gate or gate not in valid_gates:
            errors.append(
                f"{TRACEABILITY_REL}: `{req_id}` references unknown gate `{gate}` (not in {ROADMAP_REL})."
            )

        invariants = req.get("invariants")
        if not isinstance(invariants, list) or not invariants:
            errors.append(f"{TRACEABILITY_REL}: `{req_id}` missing non-empty `invariants`.")
        else:
            for inv in invariants:
                if inv not in valid_contracts:
                    errors.append(
                        f"{TRACEABILITY_REL}: `{req_id}` references unknown contract `{inv}` (not in {CONTRACTS_REL})."
                    )

        if not req.get("acceptance_tests"):
            errors.append(f"{TRACEABILITY_REL}: `{req_id}` missing `acceptance_tests`.")

        deps = req.get("dependencies", [])
        if not isinstance(deps, list):
            errors.append(f"{TRACEABILITY_REL}: `{req_id}` `dependencies` must be a list.")
            continue
        for dep in deps:
            if dep not in by_id:
                errors.append(
                    f"{TRACEABILITY_REL}: `{req_id}` depends on unknown requirement `{dep}`."
                )
            elif (
                release in RELEASE_ORDER
                and by_id[dep].get("release") in RELEASE_ORDER
                and RELEASE_ORDER[by_id[dep]["release"]] > RELEASE_ORDER[release]
            ):
                errors.append(
                    f"{TRACEABILITY_REL}: invalid cross-release dependency `{req_id}` ({release}) -> `{dep}` ({by_id[dep]['release']})."
                )

    # 3. Check DAG (zero dependency cycles)
    WHITE, GRAY, BLACK = 0, 1, 2
    color = {rid: WHITE for rid in by_id}

    def dfs(node: str, stack: list[str]) -> None:
        color[node] = GRAY
        for dep in by_id[node].get("dependencies", []):
            if dep not in by_id:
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


def check_doc_gate_references(doc_path: Path, valid_gates: set[str], label: str) -> list[str]:
    """Verify every G-* gate ID mentioned in a document exists in FINAL_ROADMAP.md."""
    errors: list[str] = []
    found = sorted(set(re.findall(r"\bG-[A-Z0-9-]+\b", doc_path.read_text(encoding="utf-8"))))
    unknown = [g for g in found if g not in valid_gates]
    if unknown:
        errors.append(
            f"{label}: references undefined gate ID(s) not present in {ROADMAP_REL}: {', '.join(unknown)}"
        )
    return errors


def check_release_evidence_gate(toml_data: dict, target_release: str) -> list[str]:
    """Real release promotion gate: blocks open/required/missing/fake/doc-only evidence."""
    if target_release not in RELEASE_ORDER:
        return [f"Unsupported target release `{target_release}` (expected one of {sorted(RELEASE_ORDER)})."]

    target_rank = RELEASE_ORDER[target_release]
    errors: list[str] = []
    reqs = toml_data.get("requirement", [])

    for req in reqs:
        req_id = req.get("id", "<unknown>")
        rel = req.get("release")
        if rel not in RELEASE_ORDER or RELEASE_ORDER[rel] > target_rank:
            continue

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

        has_verifiable_digest = False
        for item in evidence:
            if not isinstance(item, str) or not item.strip():
                errors.append(f"BLOCKED [{target_release}] `{req_id}`: empty evidence entry.")
                continue
            for marker in FAKE_OR_DOC_ONLY_EVIDENCE_MARKERS:
                if marker.lower() in item.lower():
                    errors.append(
                        f"BLOCKED [{target_release}] `{req_id}`: fake or doc-only evidence rejected (`{item}`)."
                    )
                    break
            if HEX_SHA_RE.search(item):
                has_verifiable_digest = True

        if not has_verifiable_digest:
            errors.append(
                f"BLOCKED [{target_release}] `{req_id}`: evidence lacks a verifiable 40-char commit SHA or sha256 digest."
            )

    return errors


def _has_valid_image_magic(suffix: str, data: bytes) -> bool:
    """Validate magic bytes for allowlisted image extensions in binary asset dirs."""
    if suffix == ".png":
        return data.startswith(b"\x89PNG\r\n\x1a\n")
    if suffix in (".jpg", ".jpeg"):
        return data.startswith(b"\xff\xd8\xff")
    if suffix == ".webp":
        return len(data) >= 12 and data[:4] == b"RIFF" and data[8:12] == b"WEBP"
    if suffix == ".ico":
        return data.startswith(b"\x00\x00\x01\x00")
    if suffix == ".icns":
        return data.startswith(b"icns")
    return False


def _list_tracked_files(repo_root: Path) -> list[str]:
    """Return git-tracked and untracked non-ignored relative paths (or walk repo_root)."""
    proc = subprocess.run(
        [
            "git",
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
    )
    if proc.returncode == 0:
        raw = proc.stdout.decode("utf-8", errors="surrogateescape")
        return list(dict.fromkeys(rel for rel in raw.split("\0") if rel))
    rels: list[str] = []
    _fallback_skip_prefixes = (
        ".git/",
        ".ccache/",
        "build/",
        "target/",
        "tools/target/",
        "dist/",
        "vendor/",
        "ci-interop/",
        "release-assets/",
        "arch-pages-site/",
    )
    for path in sorted(repo_root.rglob("*")):
        if path.is_file():
            rel = path.relative_to(repo_root).as_posix()
            if not rel.startswith(_fallback_skip_prefixes) and not rel.startswith("build-") and not rel.startswith("cmake-build-"):
                rels.append(rel)
    return rels


def check_firmware_leak_guard(
    repo_root: Path,
    tracked_files: list[str] | None = None,
) -> list[str]:
    """Firmware/AML Leak-Guard (B5): block firmware dumps, large binary blobs, and ASL leaks."""
    errors: list[str] = []
    files = _list_tracked_files(repo_root) if tracked_files is None else tracked_files

    for rel in files:
        rel_posix = rel.replace("\\", "/")
        suffix = Path(rel_posix).suffix.lower()
        if suffix in LEAK_GUARD_FORBIDDEN_EXTENSIONS:
            errors.append(
                f"Leak-Guard (B5): forbidden firmware/AML extension `{suffix}` in tracked file `{rel_posix}`."
            )

        path = repo_root / rel_posix
        if not path.is_file():
            continue

        data = path.read_bytes()
        if b"\x00" in data:
            is_binary = True
        else:
            try:
                data.decode("utf-8")
                is_binary = False
            except UnicodeDecodeError:
                is_binary = True

        if rel_posix.startswith(LEAK_GUARD_CLEANROOM_PREFIX):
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
        if is_binary and len(data) > LEAK_GUARD_MAX_BINARY_BYTES:
            if not rel_posix.startswith(LEAK_GUARD_ALLOWED_BINARY_DIRS):
                errors.append(
                    f"Leak-Guard (B5): binary blob > 64 KiB ({len(data)} bytes) outside allowed directories: `{rel_posix}`."
                )
            elif suffix not in LEAK_GUARD_ALLOWED_IMAGE_EXTENSIONS or not _has_valid_image_magic(suffix, data):
                errors.append(
                    f"Leak-Guard (B5): binary blob > 64 KiB ({len(data)} bytes) in allowed directory lacks allowlisted image extension/magic bytes: `{rel_posix}`."
                )

        if is_binary and len(data) >= 36 and data[:4] in ACPI_TABLE_SIGNATURES:
            sig = data[:4].decode("ascii")
            errors.append(
                f"Leak-Guard (B5): ACPI `{sig}` binary table header detected: `{rel_posix}`."
            )

        if DEFINITION_BLOCK_RE.search(data):
            errors.append(
                f"Leak-Guard (B5): ASL `DefinitionBlock` signature detected: `{rel_posix}`."
            )

    return errors


def check_repo_consistency(
    repo_root: Path,
    *,
    mode: str = "design",
    target_release: str | None = None,
) -> list[str]:
    errors: list[str] = []

    # 0. Mandatory architecture & migration files MUST exist
    missing_files = [rel for rel in MANDATORY_FILES if not (repo_root / rel).is_file()]
    if missing_files:
        for rel in missing_files:
            errors.append(f"Missing mandatory architecture/migration document: {rel}")
        return errors

    plan_path = repo_root / PLAN_REL
    plan_text = plan_path.read_text(encoding="utf-8")
    errors.extend(check_dod_arithmetic(plan_text))
    v11_architecture_docs = (
        "docs/rust/execution/decisions/ADR-15a-clock-boot-id-and-execution-ports.md",
        "docs/rust/execution/decisions/ADR-15b-sim-runtime-numerics-and-world-snapshot.md",
        "docs/rust/execution/decisions/ADR-16-kernel-deadman-switch-and-os-isolation.md",
        "docs/architecture/PHASE_0B_FEASIBILITY_REPORT.md",
    )
    for extra_rel in v11_architecture_docs:
        extra_path = repo_root / extra_rel
        if not extra_path.is_file():
            errors.append(f"Missing required v1.1 architecture doc: `{extra_rel}`.")
        else:
            extra_text = extra_path.read_text(encoding="utf-8")
            for phrase in FORBIDDEN_CONTRADICTION_PHRASES:
                if phrase in extra_text:
                    errors.append(f"{extra_rel} contains forbidden contradiction phrase: {phrase!r}")

    # 1. Check WriteState completeness & transition closure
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
    valid_contracts = parse_contract_ids((repo_root / CONTRACTS_REL).read_text(encoding="utf-8"))
    valid_gates = parse_roadmap_gates((repo_root / ROADMAP_REL).read_text(encoding="utf-8"))
    if len(valid_contracts) < 13:
        errors.append(f"{CONTRACTS_REL}: expected >= 13 contracts (C01..C13), found {len(valid_contracts)}.")
    if len(valid_gates) < 20:
        errors.append(f"{ROADMAP_REL}: expected >= 20 gate headings, found {len(valid_gates)}.")

    # 3. Validate REQUIREMENTS_TRACEABILITY.toml graph
    try:
        toml_data = tomllib.loads((repo_root / TRACEABILITY_REL).read_text(encoding="utf-8"))
    except Exception as exc:  # noqa: BLE001
        errors.append(f"Failed to parse {TRACEABILITY_REL}: {exc}")
        toml_data = {}

    if toml_data:
        errors.extend(check_traceability_graph(toml_data, valid_contracts, valid_gates))

    # 4. Verify all gate IDs referenced in Master Plan, Migration Plan & v1.1 ADRs/Feasibility exist in FINAL_ROADMAP.md
    errors.extend(check_doc_gate_references(plan_path, valid_gates, PLAN_REL))
    errors.extend(check_doc_gate_references(repo_root / MIGRATION_REL, valid_gates, MIGRATION_REL))
    for v11_rel in v11_architecture_docs:
        v11_path = repo_root / v11_rel
        if v11_path.is_file():
            errors.extend(check_doc_gate_references(v11_path, valid_gates, v11_rel))

    # 5. Check live D-Bus method/signal parity across Master Plan, M16 plan, and Migration Plan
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

    # 6. Check 8 manifests parity in AGENTS.md, Master Plan & Migration Plan
    agents_text = (repo_root / AGENTS_REL).read_text(encoding="utf-8")
    if "syncs all 6 manifests" in agents_text:
        errors.append("AGENTS.md still claims `syncs all 6 manifests` (actual: 8 manifests).")
    if "syncs all 8 manifests" not in agents_text:
        errors.append("AGENTS.md missing `syncs all 8 manifests`.")
    if "8 версионируемых манифестов" not in plan_text and "8 манифестов" not in plan_text:
        errors.append("Master Plan missing `8 манифестов` reference.")
    if "8 версионируемых манифестов" not in migration_text and "8 манифестов" not in migration_text:
        errors.append(f"{MIGRATION_REL} missing `8 манифестов` reference.")

    # 7. Check zero stale references to old versioned filename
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

    # 8. Firmware/AML Leak-Guard (B5) over git-tracked files
    errors.extend(check_firmware_leak_guard(repo_root))

    # 9. Optional release evidence promotion gate (strictly separated from design check)
    if mode == "release-gate":
        if not target_release:
            errors.append("`--target-release` is required when `--mode release-gate` is selected.")
        elif toml_data:
            errors.extend(check_release_evidence_gate(toml_data, target_release))

    return errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Verify architecture docs consistency (K-1 design check) or real release evidence gate."
    )
    parser.add_argument("--repo-root", default=".")
    parser.add_argument(
        "--mode",
        choices=("design", "release-gate"),
        default="design",
        help="Check mode: `design` verifies architectural consistency; `release-gate` enforces signed/SHA release evidence.",
    )
    parser.add_argument(
        "--target-release",
        choices=tuple(sorted(RELEASE_ORDER.keys())),
        default=None,
        help="Target release for `--mode release-gate` (e.g. 1.2.0 or 2.0.0).",
    )
    args = parser.parse_args(argv)
    errors = check_repo_consistency(
        Path(args.repo_root).resolve(),
        mode=args.mode,
        target_release=args.target_release,
    )
    if errors:
        for err in errors:
            print(f"error: {err}", file=sys.stderr)
        return 1
    if args.mode == "release-gate":
        print(f"Release evidence gate ({args.target_release}): PASS")
    else:
        print("Architecture docs consistency check (K-1 design): OK")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
