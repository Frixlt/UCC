#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Extract canonical CI statistics and generate Shields.io Endpoint Badge JSON."""

from __future__ import annotations

import argparse
from dataclasses import asdict, dataclass
import json
import errno
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile
import xml.etree.ElementTree as ET

ANSI_RE = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")
RUST_SUMMARY_RE = re.compile(
    r"^test result:\s+(ok|FAILED)\.\s+(\d+)\s+passed;\s+(\d+)\s+failed;\s+(\d+)\s+ignored",
    re.MULTILINE,
)
DBUS_ATTR_RE = re.compile(r"#\[zbus\(([^\[\]]*?)\)\]", re.DOTALL)
DBUS_SIGNAL_WORD_RE = re.compile(r"\bsignal\b")
DBUS_PROPERTY_WORD_RE = re.compile(r"\bproperty\b")
DBUS_NAME_ARG_RE = re.compile(r'\bname\s*=\s*(?:r(#*)"([^"]+)"\1|"([^"]+)")')
QUOTED_STR_RE = re.compile(r'r(#*)"[^"]*"\1|"(?:\\.|[^"\\])*"')
GENERIC_ATTR_RE = re.compile(r"#\[[^\[\]]*\]", re.DOTALL)
MAX_TEXT_READ_BYTES = 32 * 1024 * 1024
SPDX_HEADER_MAX_BYTES = 64 * 1024
COMMIT_SHA_RE = re.compile(r"[0-9a-fA-F]{7,40}")

SPDX_SOURCE_EXTS = {
    ".rs",
    ".c",
    ".h",
    ".cpp",
    ".hpp",
    ".sh",
    ".py",
    ".js",
    ".cjs",
    ".nix",
    ".cmake",
    ".slint",
}
SPDX_EXCLUDED_PREFIXES = ("uccd/3rdparty/", "third_party/", "target/", "docs/")

EXIT_STALE = 10  # Distinct from argparse CLI parse error exit code 2


@dataclass(frozen=True)
class RustTestStats:
    passed: int
    failed: int
    ignored: int
    suites: int


@dataclass(frozen=True)
class CTestStats:
    passed: int
    failed: int
    skipped: int
    total: int


@dataclass(frozen=True)
class DbusApiStats:
    methods: int
    signals: int


@dataclass(frozen=True)
class SpdxStats:
    covered: int
    total: int
    missing: tuple[str, ...]

    @property
    def percent(self) -> float:
        if self.total == 0:
            return 0.0
        return (100.0 * self.covered) / self.total

    @property
    def formatted_percent(self) -> str:
        if self.total > 0 and self.covered == self.total:
            return "100%"
        return f"{min(self.percent, 99.9):.1f}%"


def strip_ansi(text: str) -> str:
    return ANSI_RE.sub("", text)


def parse_rust_test_log(text: str, *, require_passing: bool = True) -> RustTestStats:
    """Sum passed, failed, and ignored counts from `cargo test` output."""
    cleaned = strip_ansi(text)
    matches = RUST_SUMMARY_RE.findall(cleaned)
    if not matches:
        raise ValueError("No Rust `test result:` summary lines found in log.")

    passed = sum(int(m[1]) for m in matches)
    failed = sum(int(m[2]) for m in matches)
    ignored = sum(int(m[3]) for m in matches)
    any_status_failed = any(m[0] != "ok" for m in matches)

    if require_passing:
        if any_status_failed or failed > 0:
            raise ValueError(
                f"Rust test run reported failures (passed={passed}, failed={failed}, ignored={ignored})."
            )
        if passed <= 0:
            raise ValueError("Rust test run reported 0 passed tests.")

    return RustTestStats(
        passed=passed,
        failed=failed,
        ignored=ignored,
        suites=len(matches),
    )


def parse_ctest_junit(xml_text: str, *, require_passing: bool = True) -> CTestStats:
    """Parse CTest `--output-junit` XML and count passed, failed, and skipped cases."""
    try:
        root = ET.fromstring(xml_text)
    except ET.ParseError as exc:
        raise ValueError(f"Invalid CTest JUnit XML: {exc}") from exc

    if root.tag == "testsuite":
        suites = [root]
    elif root.tag == "testsuites":
        suites = list(root.findall("testsuite"))
    else:
        raise ValueError(f"Unexpected JUnit XML root element: <{root.tag}>")

    testcases = [tc for suite in suites for tc in suite.findall("testcase")]
    if not testcases:
        raise ValueError("No <testcase> elements found in CTest JUnit XML.")

    passed = 0
    failed = 0
    skipped = 0

    for tc in testcases:
        status = (tc.attrib.get("status") or "").strip().lower()
        has_failure = tc.find("failure") is not None or tc.find("error") is not None
        has_skipped = tc.find("skipped") is not None

        if has_failure or status in {"fail", "failed", "error"}:
            failed += 1
        elif has_skipped or status in {"notrun", "disabled", "skipped"}:
            skipped += 1
        else:
            passed += 1

    total = passed + failed + skipped

    if require_passing:
        if failed > 0:
            raise ValueError(
                f"CTest run reported failures (passed={passed}, failed={failed}, skipped={skipped})."
            )
        if passed <= 0:
            raise ValueError("CTest run reported 0 passed tests.")

    return CTestStats(passed=passed, failed=failed, skipped=skipped, total=total)


_RUST_CHAR_LITERAL_RE = re.compile(
    r"'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]+\}|.)|[^'\\\r\n])'"
)
_RUST_ZBUS_TOKEN_RE = re.compile(r'//|/\*|#\[zbus\(|#\[cfg\(test\)\]|"|\'|(?:[bc])?r#*"|[()]')


def _clean_rust_for_zbus(text: str) -> str:
    """Single-pass regex-accelerated comment strip + string masking outside `#[zbus(...)]` up to `#[cfg(test)]`."""
    out: list[str] = []
    i = 0
    n = len(text)
    zbus_paren_depth = 0
    while i < n:
        m = _RUST_ZBUS_TOKEN_RE.search(text, i)
        if m is None:
            out.append(text[i:])
            break
        if m.start() > i:
            out.append(text[i : m.start()])
        i = m.start()
        tok = m.group(0)
        prev_is_ident = i > 0 and (text[i - 1].isalnum() or text[i - 1] == "_")
        if tok == "#[cfg(test)]":
            break
        if tok == "//":
            nl = text.find("\n", i + 2)
            i = n if nl == -1 else nl
            continue
        if tok == "/*":
            depth = 1
            i += 2
            while i < n and depth > 0:
                if text[i] == "/" and i + 1 < n and text[i + 1] == "*":
                    depth += 1
                    i += 2
                elif text[i] == "*" and i + 1 < n and text[i + 1] == "/":
                    depth -= 1
                    i += 2
                else:
                    if text[i] == "\n":
                        out.append("\n")
                    i += 1
            continue
        if zbus_paren_depth == 0 and tok == "#[zbus(":
            out.append(tok)
            i += 7
            zbus_paren_depth = 1
            continue
        if tok.endswith('"') and len(tok) > 1:
            if not prev_is_ident:
                hashes = tok.count("#")
                closing = '"' + ("#" * hashes)
                end_idx = text.find(closing, m.end())
                end_pos = n if end_idx == -1 else end_idx + len(closing)
                out.append(text[i:end_pos] if zbus_paren_depth > 0 else '""')
                i = end_pos
                continue
            out.append(tok[0])
            i += 1
            continue
        if tok == "'":
            char_match = _RUST_CHAR_LITERAL_RE.match(text, i)
            if char_match is not None:
                out.append(char_match.group(0))
                i = char_match.end()
                continue
            out.append("'")
            i += 1
            continue
        if tok == '"':
            start = i
            i += 1
            while i < n:
                c = text[i]
                i += 1
                if c == "\\" and i < n:
                    i += 1
                elif c == '"':
                    break
            out.append(text[start:i] if zbus_paren_depth > 0 else '""')
            continue
        if zbus_paren_depth > 0:
            if tok == "(":
                zbus_paren_depth += 1
            elif tok == ")":
                zbus_paren_depth -= 1
        out.append(tok)
        i = m.end()
    return "".join(out)


def _open_file_nofollow(
    path: Path,
    *,
    root: Path | None = None,
    allow_symlink: bool = False,
) -> int:
    flags = (
        os.O_RDONLY
        | getattr(os, "O_NONBLOCK", 0)
        | getattr(os, "O_BINARY", 0)
    )
    o_nofollow = getattr(os, "O_NOFOLLOW", 0)
    o_dir = getattr(os, "O_DIRECTORY", 0)
    if not allow_symlink:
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
        not allow_symlink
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
        if not allow_symlink:
            cur = root
            for part in rel.parts:
                cur = cur / part
                if cur.is_symlink():
                    raise OSError(errno.ELOOP, "refusing symlink", str(cur))
    return os.open(str(path), flags)


def _read_regular_text_bounded(
    path: Path,
    *,
    max_bytes: int = MAX_TEXT_READ_BYTES,
    errors: str = "strict",
    label: str = "file",
    allow_symlink: bool = False,
    root: Path | None = None,
) -> str:
    try:
        fd = _open_file_nofollow(path, root=root, allow_symlink=allow_symlink)
    except OSError as exc:
        if exc.errno == errno.ELOOP or (
            exc.errno in (errno.EACCES, errno.EISDIR) and path.is_dir()
        ):
            raise ValueError(f"Invalid {label} ({path}): expected regular file ({exc})") from exc
        raise ValueError(f"Invalid {label} ({path}): {exc}") from exc
    fd_owned = True
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise ValueError(f"Invalid {label} ({path}): expected regular file")
        if st.st_size > max_bytes:
            raise ValueError(
                f"Invalid {label} ({path}): exceeds {max_bytes}-byte safety bound"
            )
        fh = os.fdopen(fd, "rb")
        fd_owned = False
        with fh:
            raw = fh.read(max_bytes + 1)
    except ValueError:
        raise
    except OSError as exc:
        raise ValueError(f"Invalid {label} ({path}): {exc}") from exc
    finally:
        if fd_owned:
            try:
                os.close(fd)
            except OSError:
                pass
    if len(raw) > max_bytes:
        raise ValueError(f"Invalid {label} ({path}): exceeds {max_bytes}-byte safety bound")
    return raw.decode("utf-8", errors=errors)


def parse_dbus_interface(text: str) -> DbusApiStats:
    """Count production D-Bus methods and signals from `crates/ucc-dbus/src/interface.rs`."""
    cleaned = _clean_rust_for_zbus(text)

    matches = list(DBUS_ATTR_RE.finditer(cleaned))
    groups: list[list[str]] = []
    prev_end: int | None = None
    for m in matches:
        if prev_end is not None:
            gap = cleaned[prev_end : m.start()]
            gap_no_attrs = GENERIC_ATTR_RE.sub("", gap)
            if not gap_no_attrs.strip():
                groups[-1].append(m.group(1))
                prev_end = m.end()
                continue
        groups.append([m.group(1)])
        prev_end = m.end()

    signals = 0
    method_names: list[str] = []
    for attr_group in groups:
        combined_no_strings = " ".join(QUOTED_STR_RE.sub('""', body) for body in attr_group)
        if DBUS_PROPERTY_WORD_RE.search(combined_no_strings):
            continue
        if DBUS_SIGNAL_WORD_RE.search(combined_no_strings):
            signals += 1
            continue
        for attr_body in attr_group:
            name_match = DBUS_NAME_ARG_RE.search(attr_body)
            if name_match:
                method_names.append(name_match.group(2) or name_match.group(3))

    unique_methods = set(method_names)

    if len(method_names) != len(unique_methods):
        raise ValueError(
            f"Duplicate D-Bus method names detected ({len(method_names)} total vs {len(unique_methods)} unique)."
        )
    if not method_names or signals <= 0:
        raise ValueError(
            f"Unexpected D-Bus API counts (methods={len(method_names)}, signals={signals})."
        )

    return DbusApiStats(methods=len(method_names), signals=signals)


GIT_SUBPROCESS_TIMEOUT_SECS = 30
SPDX_HEADER_RE = re.compile(r"SPDX-License-Identifier:[ \t]*(?:\([ \t]*)*[A-Za-z0-9]")


def _clean_git_env() -> dict[str, str]:
    """Return a copy of os.environ stripped of GIT_* overrides with isolated config."""
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env["GIT_CONFIG_GLOBAL"] = os.devnull
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    env["GIT_TERMINAL_PROMPT"] = "0"
    env["GIT_NO_REPLACE_OBJECTS"] = "1"
    return env


def scan_spdx_coverage(repo_root: Path, *, require_full: bool = True) -> SpdxStats:
    """Scan Git-tracked source files for `SPDX-License-Identifier:` headers."""
    resolved_repo_dir = str(repo_root.resolve())
    try:
        tracked_raw = subprocess.check_output(
            [
                "git",
                "-c",
                f"safe.directory={resolved_repo_dir}",
                "-C",
                resolved_repo_dir,
                "ls-files",
                "-z",
            ],
            text=True,
            env=_clean_git_env(),
            timeout=GIT_SUBPROCESS_TIMEOUT_SECS,
        )
    except (subprocess.CalledProcessError, subprocess.TimeoutExpired, FileNotFoundError) as exc:
        raise ValueError(
            f"Failed to list git-tracked files in {repo_root}: {exc}"
        ) from exc
    tracked = [rel for rel in tracked_raw.split("\0") if rel]

    checked = 0
    missing: list[str] = []

    for rel in sorted(tracked):
        if rel.startswith(SPDX_EXCLUDED_PREFIXES):
            continue
        root_resolved = Path(resolved_repo_dir)
        path = root_resolved / rel
        if path.suffix.lower() not in SPDX_SOURCE_EXTS and path.name != "CMakeLists.txt":
            continue
        if path.is_symlink():
            continue
        try:
            fd = _open_file_nofollow(path, root=root_resolved, allow_symlink=False)
        except OSError as exc:
            if exc.errno in (errno.ELOOP, errno.ENOENT, errno.ENOTDIR):
                continue
            raise ValueError(f"Failed to read tracked file {rel}: {exc}") from exc
        fd_owned = True
        try:
            st = os.fstat(fd)
            if not stat.S_ISREG(st.st_mode):
                continue
            fh = os.fdopen(fd, "rb")
            fd_owned = False
            with fh:
                head_bytes = fh.read(SPDX_HEADER_MAX_BYTES)
        except OSError as exc:
            raise ValueError(f"Failed to read tracked file {rel}: {exc}") from exc
        finally:
            if fd_owned:
                try:
                    os.close(fd)
                except OSError:
                    pass
        checked += 1
        head_lines = head_bytes.decode("utf-8", errors="replace").splitlines()[:10]
        if not any(SPDX_HEADER_RE.search(line) for line in head_lines):
            missing.append(rel)

    if checked == 0:
        raise ValueError("No eligible source files found for SPDX scan.")

    covered = checked - len(missing)
    if require_full and missing:
        raise ValueError(
            f"SPDX-License-Identifier missing in {len(missing)}/{checked} source files: {', '.join(missing[:5])}"
        )

    return SpdxStats(covered=covered, total=checked, missing=tuple(missing))


def build_tests_badge(
    rust: RustTestStats,
    ctest: CTestStats | None = None,
    *,
    ui: RustTestStats | None = None,
) -> dict[str, object]:
    if ui is not None:
        color = "brightgreen" if (rust.failed == 0 and ui.failed == 0) else "red"
        return {
            "schemaVersion": 1,
            "label": "tests",
            "message": f"{rust.passed} Rust · {ui.passed} UI",
            "color": color,
        }
    if ctest is None:
        raise ValueError("Either ctest or ui test stats must be provided.")
    color = "brightgreen" if (rust.failed == 0 and ctest.failed == 0) else "red"
    return {
        "schemaVersion": 1,
        "label": "tests",
        "message": f"{rust.passed} Rust · {ctest.passed} CTest",
        "color": color,
    }


def build_dbus_badge(dbus: DbusApiStats) -> dict[str, object]:
    return {
        "schemaVersion": 1,
        "label": "D-Bus API",
        "message": f"{dbus.methods} methods · {dbus.signals} signals",
        "color": "blueviolet",
    }


def build_spdx_badge(spdx: SpdxStats) -> dict[str, object]:
    if spdx.total > 0 and spdx.covered == spdx.total:
        color = "brightgreen"
    elif spdx.percent >= 95.0:
        color = "yellow"
    else:
        color = "red"
    return {
        "schemaVersion": 1,
        "label": "SPDX",
        "message": spdx.formatted_percent,
        "color": color,
    }


def _require_int(value: object, field: str, *, min_value: int | None = None) -> int:
    if isinstance(value, bool) or not isinstance(value, int):
        raise ValueError(
            f"Invalid integer for '{field}': expected int, got {type(value).__name__} ({value!r})"
        )
    if min_value is not None and value < min_value:
        raise ValueError(f"Invalid value for '{field}': expected >= {min_value}, got {value}")
    return value


def _coerce_meta_int(value: object, field: str, *, min_value: int = 0) -> int:
    if isinstance(value, bool) or not isinstance(value, int):
        raise ValueError(
            f"Invalid metadata field '{field}': {type(value).__name__} is not a valid integer"
        )
    if value < min_value:
        raise ValueError(
            f"Invalid metadata field '{field}': expected >= {min_value}, got {value}"
        )
    return value


def _validate_existing_meta(existing_meta: object) -> tuple[str, int, int]:
    """Validate loaded existing badge metadata fail-closed using the candidate contract."""
    if not isinstance(existing_meta, dict):
        raise ValueError(
            f"Invalid existing badge metadata: expected dict, got {type(existing_meta).__name__}"
        )
    if not existing_meta:
        raise ValueError("Invalid existing badge metadata: expected non-empty JSON object")

    if "commit_sha" not in existing_meta:
        raise ValueError("Missing required metadata field 'commit_sha'")
    prev_sha_raw = existing_meta["commit_sha"]
    if not isinstance(prev_sha_raw, str) or not COMMIT_SHA_RE.fullmatch(prev_sha_raw):
        raise ValueError(
            f"Invalid metadata field 'commit_sha': expected 7-40 hex characters, got {prev_sha_raw!r}"
        )

    if "commit_timestamp" not in existing_meta:
        raise ValueError("Missing required metadata field 'commit_timestamp'")
    prev_ts = _coerce_meta_int(
        existing_meta["commit_timestamp"], "commit_timestamp", min_value=1
    )

    if "run_number" not in existing_meta:
        raise ValueError("Missing required metadata field 'run_number'")
    prev_run = _coerce_meta_int(existing_meta["run_number"], "run_number", min_value=0)

    return prev_sha_raw.lower(), prev_ts, prev_run


def _reject_duplicate_json_keys(pairs: list[tuple[str, object]]) -> dict[str, object]:
    out: dict[str, object] = {}
    for key, value in pairs:
        if key in out:
            raise ValueError(f"Duplicate JSON key: {key!r}")
        out[key] = value
    return out


def _reject_json_constant(token: str) -> object:
    raise ValueError(f"Non-standard JSON constant not allowed: {token!r}")


def _load_json_dict(path: Path, label: str) -> dict[str, object]:
    text = _read_regular_text_bounded(path, label=label)
    try:
        raw = json.loads(
            text,
            object_pairs_hook=_reject_duplicate_json_keys,
            parse_constant=_reject_json_constant,
        )
    except (json.JSONDecodeError, ValueError) as exc:
        raise ValueError(f"Invalid JSON in {label} ({path}): {exc}") from exc
    if not isinstance(raw, dict):
        raise ValueError(
            f"Invalid {label} ({path}): expected JSON object, got {type(raw).__name__}"
        )
    return raw


def is_stale_publish(
    existing_meta: dict[str, object] | None,
    *,
    commit_timestamp: int,
    commit_sha: str,
    run_number: int,
    existing_is_descendant: bool = False,
    candidate_is_descendant: bool = False,
) -> tuple[bool, str]:
    """Return `(is_stale, reason)` to prevent older CI runs from overwriting newer badges."""
    _validate_run_metadata(commit_sha, commit_timestamp, run_number)
    if existing_meta is None:
        return False, "no existing badge metadata"

    prev_sha, prev_ts, prev_run = _validate_existing_meta(existing_meta)
    norm_commit_sha = commit_sha.lower()

    if prev_sha != norm_commit_sha and existing_is_descendant:
        return True, f"existing commit {prev_sha[:12]} is a descendant of {norm_commit_sha[:12]}"

    if prev_sha != norm_commit_sha and candidate_is_descendant:
        return False, f"candidate commit {norm_commit_sha[:12]} is a descendant of {prev_sha[:12]}"

    if prev_sha == norm_commit_sha:
        if run_number < prev_run:
            return (
                True,
                f"run_number {run_number} is older than published {prev_run} for {norm_commit_sha[:12]}",
            )
        return False, f"candidate run {run_number} is current for {norm_commit_sha[:12]}"

    if commit_timestamp < prev_ts:
        return (
            True,
            f"commit timestamp {commit_timestamp} is older than published {prev_ts}",
        )

    if commit_timestamp == prev_ts and run_number < prev_run:
        return (
            True,
            f"run_number {run_number} is older than published {prev_run} at equal commit timestamp {commit_timestamp}",
        )

    return False, "candidate run is current"


def _reject_symlink_path_components(path: Path, *, base_dir: Path | None = None) -> None:
    # Reject any symlink component along `path` and its ancestor directories (including
    # ancestors of `base_dir`, e.g. `--out-dir link_dir/nested`), exempting only
    # well-known macOS OS-level root aliases (`/var`, `/tmp`, `/etc`).
    darwin_os_aliases = (
        {Path("/var"), Path("/tmp"), Path("/etc")} if sys.platform == "darwin" else set()
    )
    candidates: list[Path] = []
    seen: set[Path] = set()

    def _add_with_parents(target: Path) -> None:
        chain = list(reversed(target.parents)) + [target]
        for cand in chain:
            if not cand.parts or cand in seen:
                continue
            if len(cand.parts) == 1 and cand.parts[0] in ("/", "\\", "."):
                continue
            seen.add(cand)
            candidates.append(cand)

    if base_dir is not None:
        _add_with_parents(base_dir)
    _add_with_parents(path)

    for candidate in candidates:
        if candidate in darwin_os_aliases:
            continue
        try:
            st = os.lstat(candidate)
        except FileNotFoundError:
            continue
        if stat.S_ISLNK(st.st_mode):
            raise OSError(errno.ELOOP, f"refusing symlink path component: {candidate}")


def _write_json(
    path: Path,
    payload: dict[str, object],
    *,
    base_dir: Path | None = None,
) -> None:
    _reject_symlink_path_components(path, base_dir=base_dir)
    path.parent.mkdir(parents=True, exist_ok=True)
    serialized = json.dumps(payload, indent=2, ensure_ascii=False, allow_nan=False) + "\n"
    tmp_path: Path | None = None
    try:
        with tempfile.NamedTemporaryFile(
            mode="w",
            encoding="utf-8",
            dir=path.parent,
            prefix=f".{path.name}.",
            suffix=".tmp",
            delete=False,
        ) as fh:
            tmp_path = Path(fh.name)
            fh.write(serialized)
            fh.flush()
            if hasattr(os, "fchmod"):
                os.fchmod(fh.fileno(), 0o644)
            os.fsync(fh.fileno())
        if not hasattr(os, "fchmod"):
            os.chmod(tmp_path, 0o644)
        os.replace(tmp_path, path)
    except BaseException:
        if tmp_path is not None:
            try:
                tmp_path.unlink(missing_ok=True)
            except OSError:
                pass
        raise


def cmd_parse_rust(args: argparse.Namespace) -> int:
    stats = parse_rust_test_log(
        _read_regular_text_bounded(Path(args.log), errors="replace", label="rust_log"),
        require_passing=not args.allow_failures,
    )
    payload = asdict(stats)
    if args.out:
        out_path = Path(args.out)
        _write_json(out_path, payload, base_dir=out_path.parent)
    print(json.dumps(payload))
    return 0


def cmd_parse_ctest(args: argparse.Namespace) -> int:
    stats = parse_ctest_junit(
        _read_regular_text_bounded(Path(args.junit), errors="replace", label="ctest_junit"),
        require_passing=not args.allow_failures,
    )
    payload = asdict(stats)
    if args.out:
        out_path = Path(args.out)
        _write_json(out_path, payload, base_dir=out_path.parent)
    print(json.dumps(payload))
    return 0


def cmd_scan_repo(args: argparse.Namespace) -> int:
    repo_root = Path(args.repo_root).resolve()
    interface_path = repo_root / "crates/ucc-dbus/src/interface.rs"
    dbus = parse_dbus_interface(
        _read_regular_text_bounded(interface_path, label="dbus_interface", root=repo_root)
    )
    spdx = scan_spdx_coverage(repo_root, require_full=not args.allow_missing_spdx)
    payload = {
        "dbus": asdict(dbus),
        "spdx": {
            "covered": spdx.covered,
            "total": spdx.total,
            "percent": round(spdx.percent, 2),
            "formatted_percent": spdx.formatted_percent,
            "missing_count": len(spdx.missing),
        },
    }
    if args.out:
        out_path = Path(args.out)
        _write_json(out_path, payload, base_dir=out_path.parent)
    print(json.dumps(payload))
    return 0


def _resolve_commit_sha(repo_dir: str, sha: str) -> str:
    """Resolve a commit SHA to its canonical lowercase 40-char object ID if possible."""
    if not sha or not COMMIT_SHA_RE.fullmatch(sha):
        return sha.lower()
    try:
        proc = subprocess.run(
            [
                "git",
                "-c",
                f"safe.directory={repo_dir}",
                "-C",
                repo_dir,
                "rev-parse",
                "--verify",
                f"{sha}^{{commit}}",
            ],
            check=False,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            env=_clean_git_env(),
            timeout=GIT_SUBPROCESS_TIMEOUT_SECS,
        )
    except FileNotFoundError as exc:
        raise ValueError(
            f"git executable not found while resolving commit {sha}: {exc}"
        ) from exc
    except subprocess.TimeoutExpired as exc:
        raise ValueError(
            f"git timed out after {GIT_SUBPROCESS_TIMEOUT_SECS}s while resolving commit {sha}: {exc}"
        ) from exc
    if proc.returncode == 0:
        resolved = proc.stdout.strip().lower()
        if re.fullmatch(r"[0-9a-f]{40}", resolved):
            return resolved
    return sha.lower()


def _validate_run_metadata(
    commit_sha: str,
    commit_timestamp: int,
    run_number: int,
) -> None:
    if not isinstance(commit_sha, str) or not COMMIT_SHA_RE.fullmatch(commit_sha):
        raise ValueError(
            f"Invalid --commit-sha {commit_sha!r}: expected 7-40 hex characters."
        )
    if isinstance(commit_timestamp, bool) or not isinstance(commit_timestamp, int) or commit_timestamp <= 0:
        raise ValueError(
            f"Invalid --commit-timestamp {commit_timestamp!r}: expected positive integer."
        )
    if isinstance(run_number, bool) or not isinstance(run_number, int) or run_number < 0:
        raise ValueError(
            f"Invalid --run-number {run_number!r}: expected non-negative integer."
        )


def cmd_check_freshness(args: argparse.Namespace) -> int:
    _validate_run_metadata(args.commit_sha, args.commit_timestamp, args.run_number)
    meta_path = Path(args.existing_meta)
    existing_meta: dict[str, object] | None = None
    prev_sha: str | None = None
    try:
        existing_meta = _load_json_dict(meta_path, "existing_meta")
    except ValueError as exc:
        cause = exc.__cause__
        if isinstance(cause, FileNotFoundError) and cause.errno == errno.ENOENT:
            existing_meta = None
        else:
            raise
    if existing_meta is not None:
        prev_sha, _prev_ts, _prev_run = _validate_existing_meta(existing_meta)

    existing_is_descendant = False
    candidate_is_descendant = False
    resolved_commit_sha = args.commit_sha.lower()
    effective_meta = existing_meta

    if existing_meta is not None and args.repo_root:
        assert prev_sha is not None
        repo_dir = str(Path(args.repo_root).resolve())
        try:
            shallow_proc = subprocess.run(
                [
                    "git",
                    "-c",
                    f"safe.directory={repo_dir}",
                    "-C",
                    repo_dir,
                    "rev-parse",
                    "--is-shallow-repository",
                ],
                check=False,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                env=_clean_git_env(),
                timeout=GIT_SUBPROCESS_TIMEOUT_SECS,
            )
        except FileNotFoundError as exc:
            raise ValueError(
                f"git executable not found while checking repository {repo_dir}: {exc}"
            ) from exc
        except subprocess.TimeoutExpired as exc:
            raise ValueError(
                f"git timed out after {GIT_SUBPROCESS_TIMEOUT_SECS}s while checking repository {repo_dir}: {exc}"
            ) from exc

        if shallow_proc.returncode != 0:
            err_detail = (
                shallow_proc.stderr.strip() or f"exit status {shallow_proc.returncode}"
            )
            raise ValueError(
                f"Invalid git repository for --repo-root ({repo_dir}): {err_detail}"
            )

        is_shallow = shallow_proc.stdout.strip().lower() == "true"
        if is_shallow:
            print(
                f"warning: repository at {repo_dir} is shallow; git ancestry checks "
                "may be incomplete and fall back to timestamp/run_number",
                file=sys.stderr,
            )

        norm_cand_sha = _resolve_commit_sha(repo_dir, args.commit_sha)
        norm_prev_sha = _resolve_commit_sha(repo_dir, prev_sha)
        resolved_commit_sha = norm_cand_sha
        effective_meta = dict(existing_meta)
        effective_meta["commit_sha"] = norm_prev_sha

        if norm_prev_sha != norm_cand_sha:
            try:
                proc = subprocess.run(
                    [
                        "git",
                        "-c",
                        f"safe.directory={repo_dir}",
                        "-C",
                        repo_dir,
                        "merge-base",
                        "--is-ancestor",
                        norm_cand_sha,
                        norm_prev_sha,
                    ],
                    check=False,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.PIPE,
                    text=True,
                    env=_clean_git_env(),
                    timeout=GIT_SUBPROCESS_TIMEOUT_SECS,
                )
            except FileNotFoundError as exc:
                raise ValueError(
                    f"git executable not found while checking ancestry in {repo_dir}: {exc}"
                ) from exc
            except subprocess.TimeoutExpired as exc:
                raise ValueError(
                    f"git timed out after {GIT_SUBPROCESS_TIMEOUT_SECS}s while checking ancestry in {repo_dir}: {exc}"
                ) from exc

            if proc.returncode == 0:
                existing_is_descendant = True
            elif proc.returncode not in (0, 1):
                err_detail = proc.stderr.strip() or f"exit status {proc.returncode}"
                print(
                    f"warning: git merge-base --is-ancestor {norm_cand_sha[:12]} {norm_prev_sha[:12]} "
                    f"exited with status {proc.returncode} ({err_detail}); "
                    "falling back to timestamp/run_number comparison",
                    file=sys.stderr,
                )

            if not existing_is_descendant and proc.returncode in (0, 1):
                try:
                    proc_cand = subprocess.run(
                        [
                            "git",
                            "-c",
                            f"safe.directory={repo_dir}",
                            "-C",
                            repo_dir,
                            "merge-base",
                            "--is-ancestor",
                            norm_prev_sha,
                            norm_cand_sha,
                        ],
                        check=False,
                        stdout=subprocess.DEVNULL,
                        stderr=subprocess.PIPE,
                        text=True,
                        env=_clean_git_env(),
                        timeout=GIT_SUBPROCESS_TIMEOUT_SECS,
                    )
                except FileNotFoundError as exc:
                    raise ValueError(
                        f"git executable not found while checking ancestry in {repo_dir}: {exc}"
                    ) from exc
                except subprocess.TimeoutExpired as exc:
                    raise ValueError(
                        f"git timed out after {GIT_SUBPROCESS_TIMEOUT_SECS}s while checking ancestry in {repo_dir}: {exc}"
                    ) from exc

                if proc_cand.returncode == 0:
                    candidate_is_descendant = True
                elif proc_cand.returncode not in (0, 1):
                    err_detail = (
                        proc_cand.stderr.strip() or f"exit status {proc_cand.returncode}"
                    )
                    print(
                        f"warning: git merge-base --is-ancestor {norm_prev_sha[:12]} {norm_cand_sha[:12]} "
                        f"exited with status {proc_cand.returncode} ({err_detail}); "
                        "falling back to timestamp/run_number comparison",
                        file=sys.stderr,
                    )

    stale, reason = is_stale_publish(
        effective_meta,
        commit_timestamp=args.commit_timestamp,
        commit_sha=resolved_commit_sha,
        run_number=args.run_number,
        existing_is_descendant=existing_is_descendant,
        candidate_is_descendant=candidate_is_descendant,
    )
    print(f"freshness: stale={stale} ({reason})")
    return EXIT_STALE if stale else 0


def cmd_generate(args: argparse.Namespace) -> int:
    _validate_run_metadata(args.commit_sha, args.commit_timestamp, args.run_number)
    if not isinstance(args.run_id, str) or not args.run_id.strip():
        raise ValueError("Invalid --run-id: expected non-empty string.")
    rust_raw = _load_json_dict(Path(args.rust_stats), "rust_stats")
    has_ctest = bool(args.ctest_stats)
    has_ui = bool(args.ui_stats)
    if has_ctest == has_ui:
        raise ValueError("Specify exactly one of --ctest-stats or --ui-stats.")
    repo_raw = _load_json_dict(Path(args.repo_stats), "repo_stats")

    dbus_raw = repo_raw.get("dbus")
    if not isinstance(dbus_raw, dict):
        raise ValueError("Missing or invalid 'dbus' object in repo_stats.")
    spdx_raw = repo_raw.get("spdx")
    if not isinstance(spdx_raw, dict):
        raise ValueError("Missing or invalid 'spdx' object in repo_stats.")

    rust = RustTestStats(
        passed=_require_int(rust_raw.get("passed"), "rust.passed", min_value=0),
        failed=_require_int(rust_raw.get("failed"), "rust.failed", min_value=0),
        ignored=_require_int(rust_raw.get("ignored"), "rust.ignored", min_value=0),
        suites=_require_int(rust_raw.get("suites"), "rust.suites", min_value=0),
    )
    ctest: CTestStats | None = None
    ui: RustTestStats | None = None
    if has_ctest:
        ctest_raw = _load_json_dict(Path(args.ctest_stats), "ctest_stats")
        ctest = CTestStats(
            passed=_require_int(ctest_raw.get("passed"), "ctest.passed", min_value=0),
            failed=_require_int(ctest_raw.get("failed"), "ctest.failed", min_value=0),
            skipped=_require_int(ctest_raw.get("skipped"), "ctest.skipped", min_value=0),
            total=_require_int(ctest_raw.get("total"), "ctest.total", min_value=0),
        )
    else:
        ui_raw = _load_json_dict(Path(args.ui_stats), "ui_stats")
        ui = RustTestStats(
            passed=_require_int(ui_raw.get("passed"), "ui.passed", min_value=0),
            failed=_require_int(ui_raw.get("failed"), "ui.failed", min_value=0),
            ignored=_require_int(ui_raw.get("ignored"), "ui.ignored", min_value=0),
            suites=_require_int(ui_raw.get("suites"), "ui.suites", min_value=0),
        )
    dbus = DbusApiStats(
        methods=_require_int(dbus_raw.get("methods"), "dbus.methods", min_value=0),
        signals=_require_int(dbus_raw.get("signals"), "dbus.signals", min_value=0),
    )
    spdx = SpdxStats(
        covered=_require_int(spdx_raw.get("covered"), "spdx.covered", min_value=0),
        total=_require_int(spdx_raw.get("total"), "spdx.total", min_value=0),
        missing=(),
    )

    if rust.failed != 0 or rust.passed <= 0 or rust.ignored < 0 or rust.suites <= 0:
        raise ValueError(f"Refusing to publish failing/empty Rust stats: {rust}")
    if ctest is not None and (
        ctest.failed != 0
        or ctest.passed <= 0
        or ctest.skipped < 0
        or ctest.total != ctest.passed + ctest.failed + ctest.skipped
    ):
        raise ValueError(f"Refusing to publish failing/empty CTest stats: {ctest}")
    if ui is not None and (ui.failed != 0 or ui.passed <= 0 or ui.ignored < 0 or ui.suites <= 0):
        raise ValueError(f"Refusing to publish failing/empty UI stats: {ui}")
    if dbus.methods <= 0 or dbus.signals <= 0:
        raise ValueError(f"Refusing to publish invalid D-Bus stats: {dbus}")
    if spdx.total <= 0 or not (0 <= spdx.covered <= spdx.total):
        raise ValueError(f"Refusing to publish invalid SPDX stats: {spdx}")

    out_dir = Path(args.out_dir)
    _write_json(out_dir / "tests.json", build_tests_badge(rust, ctest, ui=ui), base_dir=out_dir)
    _write_json(out_dir / "dbus.json", build_dbus_badge(dbus), base_dir=out_dir)
    _write_json(out_dir / "spdx.json", build_spdx_badge(spdx), base_dir=out_dir)
    meta_payload: dict[str, object] = {
        "commit_sha": args.commit_sha,
        "commit_timestamp": args.commit_timestamp,
        "run_id": args.run_id,
        "run_number": args.run_number,
        "rust": asdict(rust),
        "dbus": asdict(dbus),
        "spdx": {
            "covered": spdx.covered,
            "total": spdx.total,
            "percent": round(spdx.percent, 2),
        },
    }
    if ctest is not None:
        meta_payload["ctest"] = asdict(ctest)
    if ui is not None:
        meta_payload["ui"] = asdict(ui)
    _write_json(out_dir / "meta.json", meta_payload, base_dir=out_dir)
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Parse CI test/repo stats and emit Shields.io Endpoint Badge JSON."
    )
    sub = parser.add_subparsers(dest="command", required=True)

    p_rust = sub.add_parser("parse-rust", help="Parse cargo test stdout/stderr log.")
    p_rust.add_argument("--log", required=True)
    p_rust.add_argument("--out")
    p_rust.add_argument("--allow-failures", action="store_true")
    p_rust.set_defaults(func=cmd_parse_rust)

    p_ctest = sub.add_parser("parse-ctest", help="Parse CTest JUnit XML report.")
    p_ctest.add_argument("--junit", required=True)
    p_ctest.add_argument("--out")
    p_ctest.add_argument("--allow-failures", action="store_true")
    p_ctest.set_defaults(func=cmd_parse_ctest)

    p_repo = sub.add_parser("scan-repo", help="Count D-Bus API and SPDX coverage.")
    p_repo.add_argument("--repo-root", default=".")
    p_repo.add_argument("--out")
    p_repo.add_argument("--allow-missing-spdx", action="store_true")
    p_repo.set_defaults(func=cmd_scan_repo)

    p_fresh = sub.add_parser(
        "check-freshness",
        help=f"Exit 0 if safe to publish, or {EXIT_STALE} if candidate run is stale.",
    )
    p_fresh.add_argument("--existing-meta", required=True)
    p_fresh.add_argument("--commit-sha", required=True)
    p_fresh.add_argument("--commit-timestamp", required=True, type=int)
    p_fresh.add_argument("--run-number", required=True, type=int)
    p_fresh.add_argument("--repo-root")
    p_fresh.set_defaults(func=cmd_check_freshness)

    p_gen = sub.add_parser("generate", help="Generate tests.json, dbus.json, spdx.json, meta.json.")
    p_gen.add_argument("--rust-stats", required=True)
    p_gen.add_argument("--ctest-stats")
    p_gen.add_argument("--ui-stats")
    p_gen.add_argument("--repo-stats", required=True)
    p_gen.add_argument("--out-dir", required=True)
    p_gen.add_argument("--commit-sha", required=True)
    p_gen.add_argument("--commit-timestamp", required=True, type=int)
    p_gen.add_argument("--run-id", required=True)
    p_gen.add_argument("--run-number", required=True, type=int)
    p_gen.set_defaults(func=cmd_generate)

    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        return int(args.func(args))
    except (ValueError, OSError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
