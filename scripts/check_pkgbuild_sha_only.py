#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Detect whether a pull_request diff modifies only `_release_sha256` in `PKGBUILD`."""

from __future__ import annotations

import argparse
import pathlib
import re
import subprocess
import sys

_OLD_SHA_RE = re.compile(r"^-_release_sha256='([0-9a-f]{64}|SKIP)'$")
_NEW_SHA_RE = re.compile(r"^\+_release_sha256='[0-9a-f]{64}'$")


def is_pkgbuild_sha_only_diff(name_status: str, raw_diff: str, unified_diff: str) -> bool:
    """Return True iff the diff changes only `_release_sha256='...'` in `PKGBUILD`."""
    status_lines = [line for line in name_status.splitlines() if line.strip()]
    if status_lines != ["M\tPKGBUILD"]:
        return False

    raw_lines = [line for line in raw_diff.splitlines() if line.strip()]
    if len(raw_lines) != 1 or not raw_lines[0].startswith(":"):
        return False
    parts = raw_lines[0].split()
    if len(parts) < 5:
        return False
    old_mode = parts[0][1:]
    new_mode = parts[1]
    if old_mode != new_mode:
        return False

    change_lines: list[str] = []
    for line in unified_diff.splitlines():
        if line.startswith("+++ ") or line.startswith("--- "):
            continue
        if line.startswith("\\"):
            return False
        if line.startswith(("+", "-")):
            change_lines.append(line)

    if len(change_lines) != 2:
        return False

    removed = [line for line in change_lines if line.startswith("-")]
    added = [line for line in change_lines if line.startswith("+")]
    if len(removed) != 1 or len(added) != 1:
        return False

    return bool(_OLD_SHA_RE.match(removed[0]) and _NEW_SHA_RE.match(added[0]))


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
        raw_diff = _run_git(repo_root, ["diff", "--raw", base_ref, head_ref, "--", "PKGBUILD"])
        unified_diff = _run_git(
            repo_root,
            ["diff", "--unified=0", "--no-color", base_ref, head_ref, "--", "PKGBUILD"],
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
