#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Detect whether a pull_request diff modifies only `_release_sha256` in `PKGBUILD`."""

from __future__ import annotations

import argparse
import pathlib
import re
import subprocess
import sys

_ALLOWED_PKGBUILDS: frozenset[str] = frozenset(
    {
        "PKGBUILD",
        "kernel/uwcc-rs/packaging/arch/PKGBUILD",
    }
)
_OLD_SHA_RE = re.compile(r"^-_release_sha256='([0-9a-f]{64}|SKIP)'$")
_NEW_SHA_RE = re.compile(r"^\+_release_sha256='[0-9a-f]{64}'$")


def is_pkgbuild_sha_only_diff(name_status: str, raw_diff: str, unified_diff: str) -> bool:
    """Return True iff the diff changes only `_release_sha256='...'` in allowlisted PKGBUILDs."""
    status_lines = [line for line in name_status.splitlines() if line.strip()]
    if not status_lines:
        return False
    changed_paths: list[str] = []
    for line in status_lines:
        parts = line.split("\t")
        if len(parts) != 2 or parts[0] != "M" or parts[1] not in _ALLOWED_PKGBUILDS:
            return False
        if parts[1] in changed_paths:
            return False
        changed_paths.append(parts[1])

    raw_lines = [line for line in raw_diff.splitlines() if line.strip()]
    if len(raw_lines) != len(changed_paths):
        return False
    raw_paths: set[str] = set()
    for raw_line in raw_lines:
        if not raw_line.startswith(":"):
            return False
        meta, sep, path_part = raw_line.partition("\t")
        parts = meta.split()
        if not sep or len(parts) != 5 or path_part not in _ALLOWED_PKGBUILDS:
            return False
        old_mode = parts[0][1:]
        new_mode = parts[1]
        if old_mode != new_mode:
            return False
        raw_paths.add(path_part)
    if raw_paths != set(changed_paths):
        return False

    # Group +/- lines per file section when `diff --git` headers are present (multi-file
    # or full git diff), or treat as a single file section when unified_diff is a raw hunk.
    sections: list[list[str]] = []
    current: list[str] | None = None
    in_hunk = False
    for line in unified_diff.splitlines():
        if line.startswith("diff --git "):
            current = []
            sections.append(current)
            in_hunk = False
            continue
        if line.startswith("@@ "):
            in_hunk = True
            continue
        if not in_hunk and (line.startswith("+++ ") or line.startswith("--- ")):
            continue
        if line.startswith("\\"):
            return False
        if line.startswith(("+", "-")):
            if current is None:
                current = []
                sections.append(current)
            current.append(line)

    if len(sections) != len(changed_paths):
        return False

    for change_lines in sections:
        if len(change_lines) != 2:
            return False
        removed = [line for line in change_lines if line.startswith("-")]
        added = [line for line in change_lines if line.startswith("+")]
        if len(removed) != 1 or len(added) != 1:
            return False
        if not (_OLD_SHA_RE.match(removed[0]) and _NEW_SHA_RE.match(added[0])):
            return False

    return True


def _run_git(repo_root: pathlib.Path, args: list[str]) -> str:
    proc = subprocess.run(
        ["git", "-C", str(repo_root), *args],
        check=True,
        capture_output=True,
        text=True,
    )
    return proc.stdout


def detect_pkgbuild_sha_only(
    event_name: str,
    repo_root: pathlib.Path,
    base_ref: str = "HEAD^1",
    head_ref: str = "HEAD",
) -> bool:
    """Inspect git diff for `event_name` and return True only on verified sha-only PRs."""
    if event_name != "pull_request":
        return False

    try:
        _run_git(repo_root, ["rev-parse", "--verify", base_ref])
        _run_git(repo_root, ["rev-parse", "--verify", head_ref])
        name_status = _run_git(repo_root, ["diff", "--name-status", base_ref, head_ref])
        allowed_args = sorted(_ALLOWED_PKGBUILDS)
        raw_diff = _run_git(repo_root, ["diff", "--raw", base_ref, head_ref, "--", *allowed_args])
        unified_diff = _run_git(
            repo_root,
            ["diff", "--unified=0", "--no-color", base_ref, head_ref, "--", *allowed_args],
        )
    except (subprocess.CalledProcessError, OSError):
        return False

    return is_pkgbuild_sha_only_diff(name_status, raw_diff, unified_diff)


def main(argv: list[str] | None = None) -> int:
    """CLI entrypoint writing `pkgbuild_sha_only=true|false` to stdout and optional GITHUB_OUTPUT."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--event-name", required=True)
    parser.add_argument("--base-ref", default="HEAD^1")
    parser.add_argument("--head-ref", default="HEAD")
    parser.add_argument("--repo-root", default=".")
    parser.add_argument("--github-output", default=None)
    args = parser.parse_args(argv)

    result = detect_pkgbuild_sha_only(
        event_name=args.event_name,
        repo_root=pathlib.Path(args.repo_root),
        base_ref=args.base_ref,
        head_ref=args.head_ref,
    )
    output_line = f"pkgbuild_sha_only={'true' if result else 'false'}"
    print(output_line)
    if args.github_output:
        out_path = pathlib.Path(args.github_output)
        with out_path.open("a", encoding="utf-8") as fh:
            fh.write(output_line + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
