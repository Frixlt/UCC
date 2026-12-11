#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Detect whether a pull_request diff modifies only `_release_sha256` in `PKGBUILD`."""

from __future__ import annotations

import argparse
import os
import errno
import os
import pathlib
import stat
import re
import subprocess
import sys

_ALLOWED_PKGBUILDS: frozenset[str] = frozenset(
    {
        "PKGBUILD",
        "kernel/uwcc-rs/packaging/arch/PKGBUILD",
    }
)
_DIFF_GIT_HEADER_TO_PATH: dict[str, str] = {
    f"diff --git a/{path} b/{path}": path for path in _ALLOWED_PKGBUILDS
}
_OLD_SHA_RE = re.compile(r"^-_release_sha256='([0-9a-f]{64}|SKIP)'$")
_NEW_SHA_RE = re.compile(r"^\+_release_sha256='[0-9a-f]{64}'$")
_IN_PLACE_HUNK_RE = re.compile(r"^@@ -([1-9][0-9]*) \+\1 @@(?: .*)?$")
_INDEX_HEADER_RE = re.compile(r"^index [0-9a-f]+\.\.[0-9a-f]+ (100644|100755)$")
_HEX_OID_RE = re.compile(r"^[0-9a-f]+$")
_FORBIDDEN_LINE_SEPS = ("\r", "\x0b", "\x0c", "\x1c", "\x1d", "\x1e", "\x85", "\u2028", "\u2029")
_GIT_TIMEOUT_SEC = 30


def _split_lf_strict(text: str) -> list[str] | None:
    if any(sep in text for sep in _FORBIDDEN_LINE_SEPS):
        return None
    if text.endswith("\n"):
        text = text[:-1]
    if not text:
        return []
    return text.split("\n")


def _parse_allowed_name_status(name_status: str) -> list[str] | None:
    raw_status_lines = _split_lf_strict(name_status)
    if raw_status_lines is None:
        return None
    status_lines = [line for line in raw_status_lines if line.strip()]
    if not status_lines:
        return None
    changed_paths: list[str] = []
    for line in status_lines:
        parts = line.split("\t")
        if len(parts) != 2 or parts[0] != "M" or parts[1] not in _ALLOWED_PKGBUILDS:
            return None
        if parts[1] in changed_paths:
            return None
        changed_paths.append(parts[1])
    return changed_paths


def is_pkgbuild_sha_only_diff(name_status: str, raw_diff: str, unified_diff: str) -> bool:
    """Return True iff the diff changes only `_release_sha256='...'` in allowlisted PKGBUILDs."""
    changed_paths = _parse_allowed_name_status(name_status)
    raw_diff_lines = _split_lf_strict(raw_diff)
    unified_lines = _split_lf_strict(unified_diff)
    if changed_paths is None or raw_diff_lines is None or unified_lines is None:
        return False

    raw_lines = [line for line in raw_diff_lines if line.strip()]
    if len(raw_lines) != len(changed_paths):
        return False
    raw_modes: dict[str, str] = {}
    for raw_line in raw_lines:
        if not raw_line.startswith(":"):
            return False
        meta, sep, path_part = raw_line.partition("\t")
        parts = meta.split()
        if not sep or len(parts) != 5 or path_part not in _ALLOWED_PKGBUILDS:
            return False
        old_mode = parts[0][1:]
        new_mode = parts[1]
        if (
            parts[4] != "M"
            or old_mode not in {"100644", "100755"}
            or old_mode != new_mode
            or not _HEX_OID_RE.match(parts[2])
            or not _HEX_OID_RE.match(parts[3])
            or path_part in raw_modes
        ):
            return False
        raw_modes[path_part] = old_mode
    if set(raw_modes) != set(changed_paths):
        return False

    # Group +/- lines per file section, requiring `diff --git a/<p> b/<p>`,
    # `--- a/<p>`, `+++ b/<p>`, and exactly one in-place `@@ -N +N @@` hunk
    # header per file while rejecting any unexpected line.
    sections: list[list[object]] = []
    section_paths: set[str] = set()
    current_idx: int | None = None
    in_hunk = False
    for line in unified_lines:
        if line.startswith("diff --git "):
            path = _DIFF_GIT_HEADER_TO_PATH.get(line)
            if path is None or path in section_paths:
                return False
            section_paths.add(path)
            # [path, has_index, has_minus_header, has_plus_header, hunk_count, change_lines]
            sections.append([path, False, False, False, 0, []])
            current_idx = len(sections) - 1
            in_hunk = False
            continue
        if line.startswith("@@ "):
            if current_idx is None:
                return False
            if not _IN_PLACE_HUNK_RE.match(line):
                return False
            section = sections[current_idx]
            if not (section[2] and section[3]):
                return False
            section[4] = int(section[4]) + 1
            in_hunk = True
            continue
        if not in_hunk:
            if current_idx is None:
                return False
            section = sections[current_idx]
            section_path = str(section[0])
            if line.startswith("index "):
                index_match = _INDEX_HEADER_RE.match(line)
                if (
                    section[1]
                    or section[2]
                    or index_match is None
                    or index_match.group(1) != raw_modes.get(section_path)
                ):
                    return False
                section[1] = True
                continue
            if line == f"--- a/{section_path}" and not section[2]:
                section[2] = True
                continue
            if line == f"+++ b/{section_path}" and section[2] and not section[3]:
                section[3] = True
                continue
            return False
        if line.startswith("\\"):
            return False
        if line.startswith(("+", "-")):
            assert current_idx is not None
            change_lines = sections[current_idx][5]
            assert isinstance(change_lines, list)
            change_lines.append(line)
        else:
            return False

    if len(sections) != len(changed_paths) or section_paths != set(changed_paths):
        return False

    for section in sections:
        has_index = bool(section[1])
        has_minus = bool(section[2])
        has_plus = bool(section[3])
        hunk_count = int(section[4])
        change_lines = section[5]
        assert isinstance(change_lines, list)
        if not (has_index and has_minus and has_plus) or hunk_count != 1 or len(change_lines) != 2:
            return False
        if not (change_lines[0].startswith("-") and change_lines[1].startswith("+")):
            return False
        if not (_OLD_SHA_RE.match(change_lines[0]) and _NEW_SHA_RE.match(change_lines[1])):
            return False

    return True


def _find_git_safe_dir(repo_root: pathlib.Path) -> pathlib.Path:
    resolved = repo_root.resolve()
    for candidate in (resolved, *resolved.parents):
        if (candidate / ".git").exists():
            return candidate
    return resolved


def _run_git(repo_root: pathlib.Path, args: list[str]) -> str:
    resolved_root = repo_root.resolve()
    safe_dir = _find_git_safe_dir(resolved_root)
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(
        {
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_TERMINAL_PROMPT": "0",
            "GIT_NO_REPLACE_OBJECTS": "1",
        }
    )
    proc = subprocess.run(
        [
            "git",
            "-c",
            f"safe.directory={safe_dir}",
            "-c",
            "core.quotePath=true",
            "-C",
            str(resolved_root),
            *args,
        ],
        check=True,
        capture_output=True,
        stdin=subprocess.DEVNULL,
        timeout=_GIT_TIMEOUT_SEC,
        env=env,
    )
    return proc.stdout.decode("utf-8", errors="strict")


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
        base_oid = _run_git(
            repo_root, ["rev-parse", "--verify", "--end-of-options", f"{base_ref}^{{commit}}"]
        ).strip()
        head_oid = _run_git(
            repo_root, ["rev-parse", "--verify", "--end-of-options", f"{head_ref}^{{commit}}"]
        ).strip()
        diff_base = [
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--no-renames",
            "--no-relative",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--ignore-submodules=none",
        ]
        name_status = _run_git(
            repo_root, [*diff_base, "--name-status", base_oid, head_oid, "--"]
        )
        if _parse_allowed_name_status(name_status) is None:
            return False
        allowed_args = [f":(top){p}" for p in sorted(_ALLOWED_PKGBUILDS)]
        raw_diff = _run_git(
            repo_root, [*diff_base, "--raw", base_oid, head_oid, "--", *allowed_args]
        )
        unified_diff = _run_git(
            repo_root,
            [*diff_base, "--unified=0", base_oid, head_oid, "--", *allowed_args],
        )
    except (
        subprocess.CalledProcessError,
        subprocess.TimeoutExpired,
        OSError,
        UnicodeDecodeError,
        ValueError,
    ):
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
        open_flags = (
            os.O_WRONLY
            | os.O_CREAT
            | os.O_APPEND
            | getattr(os, "O_NOFOLLOW", 0)
            | getattr(os, "O_NONBLOCK", 0)
        )
        fd = os.open(str(out_path), open_flags, 0o600)
        try:
            st = os.fstat(fd)
            if not stat.S_ISREG(st.st_mode):
                raise OSError(errno.EINVAL, "not a regular file", str(out_path))
        except BaseException:
            os.close(fd)
            raise
        with os.fdopen(fd, "a", encoding="utf-8") as fh:
            fh.write(output_line + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
