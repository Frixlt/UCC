#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Unit and git-integration tests for `scripts/check_pkgbuild_sha_only.py`."""

from __future__ import annotations

import contextlib
import io
import os
import pathlib
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO_ROOT / "scripts"))

from check_pkgbuild_sha_only import (  # noqa: E402
    _FORBIDDEN_LINE_SEPS,
    detect_pkgbuild_sha_only,
    is_pkgbuild_sha_only_diff,
    main,
)

SHA_A = "a" * 64
SHA_B = "0123456789abcdef" * 4


def _make_unified(
    old_line: str,
    new_line: str,
    extra_lines: list[str] | None = None,
    hunk_header: str = "@@ -28 +28 @@",
) -> str:
    lines = [
        "diff --git a/PKGBUILD b/PKGBUILD",
        "index 1111111..2222222 100644",
        "--- a/PKGBUILD",
        "+++ b/PKGBUILD",
        hunk_header,
        old_line,
        new_line,
    ]
    if extra_lines:
        lines.extend(extra_lines)
    return "\n".join(lines) + "\n"


class TestPkgbuildShaOnlyDiff(unittest.TestCase):
    def test_valid_sha_to_sha(self) -> None:
        self.assertTrue(
            is_pkgbuild_sha_only_diff(
                "M\tPKGBUILD\n",
                ":100644 100644 1111111 2222222 M\tPKGBUILD\n",
                _make_unified(f"-_release_sha256='{SHA_A}'", f"+_release_sha256='{SHA_B}'"),
            )
        )

    def test_valid_skip_to_sha(self) -> None:
        self.assertTrue(
            is_pkgbuild_sha_only_diff(
                "M\tPKGBUILD\n",
                ":100644 100644 1111111 2222222 M\tPKGBUILD\n",
                _make_unified("-_release_sha256='SKIP'", f"+_release_sha256='{SHA_B}'"),
            )
        )

    def test_rejects_empty_diff(self) -> None:
        self.assertFalse(is_pkgbuild_sha_only_diff("", "", ""))
        self.assertFalse(
            is_pkgbuild_sha_only_diff(
                "M\tPKGBUILD\n",
                ":100644 100644 1111111 2222222 M\tPKGBUILD\n",
                "",
            )
        )

    def test_rejects_non_modify_statuses(self) -> None:
        unified = _make_unified(f"-_release_sha256='{SHA_A}'", f"+_release_sha256='{SHA_B}'")
        for status in ("A", "D", "R100", "T"):
            with self.subTest(where="name_status", status=status):
                name_status = (
                    f"{status}\tPKGBUILD\tPKGBUILD\n" if status == "R100" else f"{status}\tPKGBUILD\n"
                )
                self.assertFalse(
                    is_pkgbuild_sha_only_diff(
                        name_status,
                        f":100644 100644 1111111 2222222 {status}\tPKGBUILD\n",
                        unified,
                    )
                )
            with self.subTest(where="raw_diff", status=status):
                self.assertFalse(
                    is_pkgbuild_sha_only_diff(
                        "M\tPKGBUILD\n",
                        f":100644 100644 1111111 2222222 {status}\tPKGBUILD\n",
                        unified,
                    )
                )

    def test_rejects_multiple_hunks_in_single_file(self) -> None:
        unified = _make_unified(
            f"-_release_sha256='{SHA_A}'",
            f"+_release_sha256='{SHA_B}'",
            extra_lines=[
                "@@ -35 +35 @@",
                f"-_release_sha256='{SHA_A}'",
                f"+_release_sha256='{SHA_B}'",
            ],
        )
        self.assertFalse(
            is_pkgbuild_sha_only_diff(
                "M\tPKGBUILD\n",
                ":100644 100644 1111111 2222222 M\tPKGBUILD\n",
                unified,
            )
        )

    def test_rejects_non_in_place_hunks(self) -> None:
        for hunk in ("@@ -0 +0 @@", "@@ -28,0 +29 @@", "@@ -28,2 +28,2 @@", "@@ -28 +29 @@"):
            with self.subTest(hunk=hunk):
                self.assertFalse(
                    is_pkgbuild_sha_only_diff(
                        "M\tPKGBUILD\n",
                        ":100644 100644 1111111 2222222 M\tPKGBUILD\n",
                        _make_unified(
                            f"-_release_sha256='{SHA_A}'",
                            f"+_release_sha256='{SHA_B}'",
                            hunk_header=hunk,
                        ),
                    )
                )

    def test_rejects_section_without_diff_git_or_foreign_path(self) -> None:
        raw = ":100644 100644 1111111 2222222 M\tPKGBUILD\n"
        no_diff_git = (
            "--- a/PKGBUILD\n"
            "+++ b/PKGBUILD\n"
            "@@ -28 +28 @@\n"
            f"-_release_sha256='{SHA_A}'\n"
            f"+_release_sha256='{SHA_B}'\n"
        )
        hunk_only = (
            "@@ -28 +28 @@\n"
            f"-_release_sha256='{SHA_A}'\n"
            f"+_release_sha256='{SHA_B}'\n"
        )
        foreign_path = (
            "diff --git a/README.md b/README.md\n"
            "--- a/README.md\n"
            "+++ b/README.md\n"
            "@@ -28 +28 @@\n"
            f"-_release_sha256='{SHA_A}'\n"
            f"+_release_sha256='{SHA_B}'\n"
        )
        mismatched_plus_path = (
            "diff --git a/PKGBUILD b/PKGBUILD\n"
            "--- a/PKGBUILD\n"
            "+++ b/README.md\n"
            "@@ -28 +28 @@\n"
            f"-_release_sha256='{SHA_A}'\n"
            f"+_release_sha256='{SHA_B}'\n"
        )
        index_after_minus = (
            "diff --git a/PKGBUILD b/PKGBUILD\n"
            "--- a/PKGBUILD\n"
            "index 1111111..2222222 100644\n"
            "+++ b/PKGBUILD\n"
            "@@ -28 +28 @@\n"
            f"-_release_sha256='{SHA_A}'\n"
            f"+_release_sha256='{SHA_B}'\n"
        )
        reversed_change_order = _make_unified(
            f"+_release_sha256='{SHA_B}'",
            f"-_release_sha256='{SHA_A}'",
        )
        for name, unified in (
            ("no_diff_git", no_diff_git),
            ("hunk_only", hunk_only),
            ("foreign_path", foreign_path),
            ("mismatched_plus_path", mismatched_plus_path),
            ("index_after_minus", index_after_minus),
            ("reversed_change_order", reversed_change_order),
        ):
            with self.subTest(case=name):
                self.assertFalse(is_pkgbuild_sha_only_diff("M\tPKGBUILD\n", raw, unified))

    def test_rejects_duplicate_and_malformed_index_headers(self) -> None:
        raw = ":100644 100644 1111111 2222222 M\tPKGBUILD\n"
        duplicate_index = (
            "diff --git a/PKGBUILD b/PKGBUILD\n"
            "index 1111111..2222222 100644\n"
            "index 3333333..4444444 100644\n"
            "--- a/PKGBUILD\n"
            "+++ b/PKGBUILD\n"
            "@@ -28 +28 @@\n"
            f"-_release_sha256='{SHA_A}'\n"
            f"+_release_sha256='{SHA_B}'\n"
        )
        self.assertFalse(is_pkgbuild_sha_only_diff("M\tPKGBUILD\n", raw, duplicate_index))

        for bad_index in (
            "index 1111111..2222222",
            "index 1111111..2222222 120000",
            "index 1111111..2222222 100644 extra",
            "index 1111111.2222222 100644",
            "index GGGGGGG..2222222 100644",
            "index AAAAAAA..2222222 100644",
            "index ..2222222 100644",
            "index ",
        ):
            with self.subTest(index_line=bad_index):
                unified = (
                    "diff --git a/PKGBUILD b/PKGBUILD\n"
                    f"{bad_index}\n"
                    "--- a/PKGBUILD\n"
                    "+++ b/PKGBUILD\n"
                    "@@ -28 +28 @@\n"
                    f"-_release_sha256='{SHA_A}'\n"
                    f"+_release_sha256='{SHA_B}'\n"
                )
                self.assertFalse(is_pkgbuild_sha_only_diff("M\tPKGBUILD\n", raw, unified))

        valid_exec_unified = (
            "diff --git a/PKGBUILD b/PKGBUILD\n"
            "index 1111111..2222222 100755\n"
            "--- a/PKGBUILD\n"
            "+++ b/PKGBUILD\n"
            "@@ -28 +28 @@\n"
            f"-_release_sha256='{SHA_A}'\n"
            f"+_release_sha256='{SHA_B}'\n"
        )
        self.assertTrue(
            is_pkgbuild_sha_only_diff(
                "M\tPKGBUILD\n",
                ":100755 100755 1111111 2222222 M\tPKGBUILD\n",
                valid_exec_unified,
            )
        )

    def test_rejects_malformed_raw_diff_oids(self) -> None:
        unified = _make_unified(f"-_release_sha256='{SHA_A}'", f"+_release_sha256='{SHA_B}'")
        for old_oid, new_oid in (
            ("AAAAAAA", "2222222"),
            ("1111111", "BBBBBBB"),
            ("ggggggg", "2222222"),
            ("1111111", "zzzzzzz"),
            ("1111111.", "2222222"),
            ("1111111", "2222222.."),
        ):
            with self.subTest(old_oid=old_oid, new_oid=new_oid):
                self.assertFalse(
                    is_pkgbuild_sha_only_diff(
                        "M\tPKGBUILD\n",
                        f":100644 100644 {old_oid} {new_oid} M\tPKGBUILD\n",
                        unified,
                    )
                )

    def test_rejects_mismatched_index_header_mode(self) -> None:
        unified_644 = _make_unified(f"-_release_sha256='{SHA_A}'", f"+_release_sha256='{SHA_B}'")
        unified_755 = unified_644.replace(" 100644\n", " 100755\n", 1)
        self.assertFalse(
            is_pkgbuild_sha_only_diff(
                "M\tPKGBUILD\n",
                ":100644 100644 1111111 2222222 M\tPKGBUILD\n",
                unified_755,
            )
        )
        self.assertFalse(
            is_pkgbuild_sha_only_diff(
                "M\tPKGBUILD\n",
                ":100755 100755 1111111 2222222 M\tPKGBUILD\n",
                unified_644,
            )
        )
        # Dual-file diff with distinct modes: matching modes pass, swapped mode fails.
        name_status = "M\tPKGBUILD\nM\tkernel/uwcc-rs/packaging/arch/PKGBUILD\n"
        raw_diff = (
            ":100644 100644 1111111 2222222 M\tPKGBUILD\n"
            ":100755 100755 3333333 4444444 M\tkernel/uwcc-rs/packaging/arch/PKGBUILD\n"
        )
        dual_matching = (
            "diff --git a/PKGBUILD b/PKGBUILD\n"
            "index 1111111..2222222 100644\n"
            "--- a/PKGBUILD\n"
            "+++ b/PKGBUILD\n"
            "@@ -31 +31 @@\n"
            f"-_release_sha256='{SHA_A}'\n"
            f"+_release_sha256='{SHA_B}'\n"
            "diff --git a/kernel/uwcc-rs/packaging/arch/PKGBUILD b/kernel/uwcc-rs/packaging/arch/PKGBUILD\n"
            "index 3333333..4444444 100755\n"
            "--- a/kernel/uwcc-rs/packaging/arch/PKGBUILD\n"
            "+++ b/kernel/uwcc-rs/packaging/arch/PKGBUILD\n"
            "@@ -22 +22 @@\n"
            f"-_release_sha256='{SHA_A}'\n"
            f"+_release_sha256='{SHA_B}'\n"
        )
        self.assertTrue(is_pkgbuild_sha_only_diff(name_status, raw_diff, dual_matching))
        self.assertFalse(
            is_pkgbuild_sha_only_diff(
                name_status,
                raw_diff,
                dual_matching.replace("3333333..4444444 100755", "3333333..4444444 100644"),
            )
        )
        # Unified section for an allowlisted path absent from raw_diff must return False, not KeyError.
        self.assertFalse(
            is_pkgbuild_sha_only_diff(
                "M\tPKGBUILD\n",
                ":100644 100644 1111111 2222222 M\tPKGBUILD\n",
                dual_matching,
            )
        )

    def test_rejects_symlink_mode_in_raw_diff(self) -> None:
        self.assertFalse(
            is_pkgbuild_sha_only_diff(
                "M\tPKGBUILD\n",
                ":120000 120000 1111111 2222222 M\tPKGBUILD\n",
                _make_unified(f"-_release_sha256='{SHA_A}'", f"+_release_sha256='{SHA_B}'"),
            )
        )

    def test_rejects_gitlink_mode_in_raw_diff(self) -> None:
        self.assertFalse(
            is_pkgbuild_sha_only_diff(
                "M\tPKGBUILD\n",
                ":160000 160000 1111111 2222222 M\tPKGBUILD\n",
                _make_unified(f"-_release_sha256='{SHA_A}'", f"+_release_sha256='{SHA_B}'"),
            )
        )

    def test_rejects_modifying_other_line(self) -> None:
        self.assertFalse(
            is_pkgbuild_sha_only_diff(
                "M\tPKGBUILD\n",
                ":100644 100644 1111111 2222222 M\tPKGBUILD\n",
                _make_unified("-_distver=1.1.2", "+_distver=1.1.3"),
            )
        )
        self.assertFalse(
            is_pkgbuild_sha_only_diff(
                "M\tPKGBUILD\n",
                ":100644 100644 1111111 2222222 M\tPKGBUILD\n",
                _make_unified(
                    f"-_release_sha256='{SHA_A}'",
                    f"+_release_sha256='{SHA_B}'",
                    extra_lines=["+echo hacked"],
                ),
            )
        )

    def test_rejects_invalid_or_uppercase_or_short_hex(self) -> None:
        for bad in (
            "SKIP",
            "A" * 64,
            "a" * 63,
            "a" * 65,
            "g" * 64,
        ):
            with self.subTest(bad=bad):
                self.assertFalse(
                    is_pkgbuild_sha_only_diff(
                        "M\tPKGBUILD\n",
                        ":100644 100644 1111111 2222222 M\tPKGBUILD\n",
                        _make_unified(f"-_release_sha256='{SHA_A}'", f"+_release_sha256='{bad}'"),
                    )
                )

    def test_rejects_noncanonical_sha_line_syntax(self) -> None:
        cases = (
            ("double_quoted_new", f"-_release_sha256='{SHA_A}'", f'+_release_sha256="{SHA_B}"'),
            ("double_quoted_both", f'-_release_sha256="{SHA_A}"', f'+_release_sha256="{SHA_B}"'),
            ("unquoted_new", f"-_release_sha256='{SHA_A}'", f"+_release_sha256={SHA_B}"),
            ("unquoted_both", f"-_release_sha256={SHA_A}", f"+_release_sha256={SHA_B}"),
            ("inline_comment_new", f"-_release_sha256='{SHA_A}'", f"+_release_sha256='{SHA_B}' # comment"),
            ("inline_comment_old", f"-_release_sha256='{SHA_A}' # comment", f"+_release_sha256='{SHA_B}'"),
            ("trailing_space_new", f"-_release_sha256='{SHA_A}'", f"+_release_sha256='{SHA_B}' "),
            ("trailing_tab_new", f"-_release_sha256='{SHA_A}'", f"+_release_sha256='{SHA_B}'\t"),
            ("trailing_space_old", f"-_release_sha256='{SHA_A}' ", f"+_release_sha256='{SHA_B}'"),
        )
        for case_name, old_line, new_line in cases:
            with self.subTest(case=case_name):
                self.assertFalse(
                    is_pkgbuild_sha_only_diff(
                        "M\tPKGBUILD\n",
                        ":100644 100644 1111111 2222222 M\tPKGBUILD\n",
                        _make_unified(old_line, new_line),
                    )
                )

    def test_rejects_context_lines_inside_hunk(self) -> None:
        header = (
            "diff --git a/PKGBUILD b/PKGBUILD\n"
            "index 1111111..2222222 100644\n"
            "--- a/PKGBUILD\n"
            "+++ b/PKGBUILD\n"
            "@@ -28 +28 @@\n"
        )
        cases = (
            (
                "leading_context",
                f"{header} pkgver=1.1.3\n-_release_sha256='{SHA_A}'\n+_release_sha256='{SHA_B}'\n",
            ),
            (
                "interleaved_context",
                f"{header}-_release_sha256='{SHA_A}'\n pkgver=1.1.3\n+_release_sha256='{SHA_B}'\n",
            ),
            (
                "trailing_context",
                _make_unified(
                    f"-_release_sha256='{SHA_A}'",
                    f"+_release_sha256='{SHA_B}'",
                    extra_lines=[" pkgver=1.1.3"],
                ),
            ),
        )
        for case_name, unified in cases:
            with self.subTest(case=case_name):
                self.assertFalse(
                    is_pkgbuild_sha_only_diff(
                        "M\tPKGBUILD\n",
                        ":100644 100644 1111111 2222222 M\tPKGBUILD\n",
                        unified,
                    )
                )

    def test_rejects_duplicate_diff_git_sections_for_same_path(self) -> None:
        for path in ("PKGBUILD", "kernel/uwcc-rs/packaging/arch/PKGBUILD"):
            section = (
                f"diff --git a/{path} b/{path}\n"
                "index 1111111..2222222 100644\n"
                f"--- a/{path}\n"
                f"+++ b/{path}\n"
                "@@ -28 +28 @@\n"
                f"-_release_sha256='{SHA_A}'\n"
                f"+_release_sha256='{SHA_B}'\n"
            )
            with self.subTest(path=path):
                self.assertFalse(
                    is_pkgbuild_sha_only_diff(
                        f"M\t{path}\n",
                        f":100644 100644 1111111 2222222 M\t{path}\n",
                        section + section,
                    )
                )

    def test_rejects_extra_changed_file(self) -> None:
        self.assertFalse(
            is_pkgbuild_sha_only_diff(
                "M\tPKGBUILD\nM\tREADME.md\n",
                ":100644 100644 1111111 2222222 M\tPKGBUILD\n",
                _make_unified(f"-_release_sha256='{SHA_A}'", f"+_release_sha256='{SHA_B}'"),
            )
        )

    def test_rejects_mode_change(self) -> None:
        self.assertFalse(
            is_pkgbuild_sha_only_diff(
                "M\tPKGBUILD\n",
                ":100644 100755 1111111 2222222 M\tPKGBUILD\n",
                _make_unified(f"-_release_sha256='{SHA_A}'", f"+_release_sha256='{SHA_B}'"),
            )
        )

    def test_rejects_no_newline_marker(self) -> None:
        self.assertFalse(
            is_pkgbuild_sha_only_diff(
                "M\tPKGBUILD\n",
                ":100644 100644 1111111 2222222 M\tPKGBUILD\n",
                _make_unified(
                    f"-_release_sha256='{SHA_A}'",
                    f"+_release_sha256='{SHA_B}'",
                    extra_lines=["\\ No newline at end of file"],
                ),
            )
        )

    def test_valid_dual_root_and_dkms_pkgbuild_sha_only(self) -> None:
        name_status = "M\tPKGBUILD\nM\tkernel/uwcc-rs/packaging/arch/PKGBUILD\n"
        raw_diff = (
            ":100644 100644 1111111 2222222 M\tPKGBUILD\n"
            ":100644 100644 3333333 4444444 M\tkernel/uwcc-rs/packaging/arch/PKGBUILD\n"
        )
        unified_missing_index = (
            "diff --git a/PKGBUILD b/PKGBUILD\n"
            "--- a/PKGBUILD\n"
            "+++ b/PKGBUILD\n"
            "@@ -31 +31 @@\n"
            f"-_release_sha256='{SHA_A}'\n"
            f"+_release_sha256='{SHA_B}'\n"
            "diff --git a/kernel/uwcc-rs/packaging/arch/PKGBUILD b/kernel/uwcc-rs/packaging/arch/PKGBUILD\n"
            "--- a/kernel/uwcc-rs/packaging/arch/PKGBUILD\n"
            "+++ b/kernel/uwcc-rs/packaging/arch/PKGBUILD\n"
            "@@ -22 +22 @@\n"
            f"-_release_sha256='{SHA_A}'\n"
            f"+_release_sha256='{SHA_B}'\n"
        )
        self.assertFalse(is_pkgbuild_sha_only_diff(name_status, raw_diff, unified_missing_index))
        unified_ok = (
            "diff --git a/PKGBUILD b/PKGBUILD\n"
            "index 1111111..2222222 100644\n"
            "--- a/PKGBUILD\n"
            "+++ b/PKGBUILD\n"
            "@@ -31 +31 @@\n"
            f"-_release_sha256='{SHA_A}'\n"
            f"+_release_sha256='{SHA_B}'\n"
            "diff --git a/kernel/uwcc-rs/packaging/arch/PKGBUILD b/kernel/uwcc-rs/packaging/arch/PKGBUILD\n"
            "index 3333333..4444444 100644\n"
            "--- a/kernel/uwcc-rs/packaging/arch/PKGBUILD\n"
            "+++ b/kernel/uwcc-rs/packaging/arch/PKGBUILD\n"
            "@@ -22 +22 @@\n"
            f"-_release_sha256='{SHA_A}'\n"
            f"+_release_sha256='{SHA_B}'\n"
        )
        self.assertTrue(is_pkgbuild_sha_only_diff(name_status, raw_diff, unified_ok))
        self.assertFalse(
            is_pkgbuild_sha_only_diff(name_status, raw_diff, unified_ok + "+pkgrel=2\n")
        )

    def test_rejects_triple_plus_or_minus_injection_inside_hunk(self) -> None:
        for injected in ("+++ $(id)", "--- malicious", "+++ b/PKGBUILD", "--- a/PKGBUILD"):
            with self.subTest(injected=injected):
                self.assertFalse(
                    is_pkgbuild_sha_only_diff(
                        "M\tPKGBUILD\n",
                        ":100644 100644 1111111 2222222 M\tPKGBUILD\n",
                        _make_unified(
                            f"-_release_sha256='{SHA_A}'",
                            f"+_release_sha256='{SHA_B}'",
                            extra_lines=[injected],
                        ),
                    )
                )

    def test_rejects_cr_and_non_lf_line_separator_injection(self) -> None:
        name_status = "M\tPKGBUILD\n"
        raw_diff = ":100644 100644 1111111 2222222 M\tPKGBUILD\n"
        expected_seps = ("\r", "\x0b", "\x0c", "\x1c", "\x1d", "\x1e", "\x85", "\u2028", "\u2029")
        self.assertEqual(_FORBIDDEN_LINE_SEPS, expected_seps)
        for sep in _FORBIDDEN_LINE_SEPS:
            with self.subTest(where="sha_line", sep=repr(sep)):
                self.assertFalse(
                    is_pkgbuild_sha_only_diff(
                        name_status,
                        raw_diff,
                        _make_unified(
                            f"-_release_sha256='{SHA_A}'",
                            f"+_release_sha256='{SHA_B}'{sep}; echo pwned",
                        ),
                    )
                )
            with self.subTest(where="hunk_header_tail", sep=repr(sep)):
                self.assertFalse(
                    is_pkgbuild_sha_only_diff(
                        name_status,
                        raw_diff,
                        _make_unified(
                            f"-_release_sha256='{SHA_A}'",
                            f"+_release_sha256='{SHA_B}'",
                            hunk_header=f"@@ -28 +28 @@ {sep}tail",
                        ),
                    )
                )
        valid_lf = _make_unified(
            f"-_release_sha256='{SHA_A}'",
            f"+_release_sha256='{SHA_B}'",
        )
        self.assertTrue(is_pkgbuild_sha_only_diff(name_status, raw_diff, valid_lf))
        with self.subTest(where="crlf_unified"):
            self.assertFalse(
                is_pkgbuild_sha_only_diff(
                    name_status,
                    raw_diff,
                    valid_lf.replace("\n", "\r\n"),
                )
            )
        with self.subTest(where="crlf_all"):
            self.assertFalse(
                is_pkgbuild_sha_only_diff(
                    name_status.replace("\n", "\r\n"),
                    raw_diff.replace("\n", "\r\n"),
                    valid_lf.replace("\n", "\r\n"),
                )
            )

    def test_non_pull_request_events_return_false(self) -> None:
        for ev in ("push", "workflow_dispatch", "schedule"):
            with self.subTest(ev=ev):
                self.assertFalse(detect_pkgbuild_sha_only(ev, REPO_ROOT))

    def test_subprocess_timeout_returns_false(self) -> None:
        with mock.patch(
            "check_pkgbuild_sha_only.subprocess.run",
            side_effect=subprocess.TimeoutExpired(cmd=["git"], timeout=30),
        ) as mock_run:
            self.assertFalse(detect_pkgbuild_sha_only("pull_request", REPO_ROOT))
        mock_run.assert_called_once()

    def test_subprocess_oserror_returns_false(self) -> None:
        for exc in (OSError("git failed"), FileNotFoundError("git")):
            with self.subTest(exc=type(exc).__name__):
                with mock.patch(
                    "check_pkgbuild_sha_only.subprocess.run",
                    side_effect=exc,
                ) as mock_run:
                    self.assertFalse(detect_pkgbuild_sha_only("pull_request", REPO_ROOT))
                mock_run.assert_called_once()


class TestGitMergeCommitIntegration(unittest.TestCase):
    def setUp(self) -> None:
        clean_env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        clean_env["GIT_CONFIG_GLOBAL"] = os.devnull
        clean_env["GIT_CONFIG_NOSYSTEM"] = "1"
        patcher = mock.patch.dict(os.environ, clean_env, clear=True)
        patcher.start()
        self.addCleanup(patcher.stop)

    def _git(self, repo: pathlib.Path, *args: str) -> str:
        proc = subprocess.run(
            ["git", "-C", str(repo), *args],
            check=True,
            capture_output=True,
            text=True,
            env=os.environ,
        )
        return proc.stdout.strip()

    def test_root_commit_without_head_parent_returns_false(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = pathlib.Path(tmp)
            self._git(repo, "init", "-b", "main")
            self._git(repo, "config", "user.name", "Test")
            self._git(repo, "config", "user.email", "test@example.com")

            (repo / "PKGBUILD").write_text(
                f"pkgname=ucc-rusted\npkgver=1.1.3\n_release_sha256='{SHA_A}'\n",
                encoding="utf-8",
            )
            self._git(repo, "add", "PKGBUILD")
            self._git(repo, "commit", "-m", "root commit")

            self.assertFalse(detect_pkgbuild_sha_only("pull_request", repo))

    def test_invalid_utf8_bytes_in_pkgbuild_returns_false(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = pathlib.Path(tmp)
            self._git(repo, "init", "-b", "main")
            self._git(repo, "config", "user.name", "Test")
            self._git(repo, "config", "user.email", "test@example.com")

            pkgbuild = repo / "PKGBUILD"
            pkgbuild.write_bytes(
                f"pkgname=ucc-rusted\npkgver=1.1.3\n_release_sha256='{SHA_A}'\n".encode("utf-8")
            )
            self._git(repo, "add", "PKGBUILD")
            self._git(repo, "commit", "-m", "init")

            self._git(repo, "checkout", "-b", "pr-bad-utf8")
            pkgbuild.write_bytes(
                f"pkgname=ucc-rusted\npkgver=1.1.3\n_release_sha256='{SHA_B}'\n# ".encode("utf-8")
                + b"\xff\xfe\n"
            )
            self._git(repo, "add", "PKGBUILD")
            self._git(repo, "commit", "-m", "invalid utf-8 bytes in PKGBUILD")

            self._git(repo, "checkout", "main")
            self._git(repo, "merge", "--no-ff", "pr-bad-utf8", "-m", "merge pr-bad-utf8")
            with mock.patch(
                "check_pkgbuild_sha_only.is_pkgbuild_sha_only_diff",
                wraps=is_pkgbuild_sha_only_diff,
            ) as spy_real_git_diff:
                self.assertFalse(detect_pkgbuild_sha_only("pull_request", repo))
            spy_real_git_diff.assert_not_called()

        # Also verify UnicodeDecodeError on an otherwise valid sha-only diff
        # (invalid UTF-8 bytes only in the `@@` hunk header tail).
        valid_name_status = b"M\tPKGBUILD\n"
        valid_raw_diff = b":100644 100644 1111111 2222222 M\tPKGBUILD\n"
        valid_unified_bad_utf8_tail = (
            b"diff --git a/PKGBUILD b/PKGBUILD\n"
            b"index 1111111..2222222 100644\n"
            b"--- a/PKGBUILD\n"
            b"+++ b/PKGBUILD\n"
            b"@@ -28 +28 @@ \xff\xfe\n"
            + f"-_release_sha256='{SHA_A}'\n".encode("utf-8")
            + f"+_release_sha256='{SHA_B}'\n".encode("utf-8")
        )
        self.assertTrue(
            is_pkgbuild_sha_only_diff(
                valid_name_status.decode("utf-8"),
                valid_raw_diff.decode("utf-8"),
                valid_unified_bad_utf8_tail.decode("utf-8", errors="replace"),
            )
        )
        responses = [
            subprocess.CompletedProcess(
                ["git"], 0, stdout=b"1111111111111111111111111111111111111111\n", stderr=b""
            ),
            subprocess.CompletedProcess(
                ["git"], 0, stdout=b"2222222222222222222222222222222222222222\n", stderr=b""
            ),
            subprocess.CompletedProcess(["git"], 0, stdout=valid_name_status, stderr=b""),
            subprocess.CompletedProcess(["git"], 0, stdout=valid_raw_diff, stderr=b""),
            subprocess.CompletedProcess(["git"], 0, stdout=valid_unified_bad_utf8_tail, stderr=b""),
        ]
        with mock.patch("check_pkgbuild_sha_only.subprocess.run", side_effect=responses) as mock_run:
            with mock.patch(
                "check_pkgbuild_sha_only.is_pkgbuild_sha_only_diff",
                wraps=is_pkgbuild_sha_only_diff,
            ) as spy_diff:
                self.assertFalse(detect_pkgbuild_sha_only("pull_request", REPO_ROOT))
        self.assertEqual(mock_run.call_count, 5)
        spy_diff.assert_not_called()

    def test_temp_repo_merge_commit_sha_only_vs_other_edit(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = pathlib.Path(tmp)
            self._git(repo, "init", "-b", "main")
            self._git(repo, "config", "user.name", "Test")
            self._git(repo, "config", "user.email", "test@example.com")

            pkgbuild = repo / "PKGBUILD"
            pkgbuild.write_text(
                f"pkgname=ucc-rusted\npkgver=1.1.3\n_release_sha256='{SHA_A}'\n",
                encoding="utf-8",
            )
            (repo / "README.md").write_text("hello\n", encoding="utf-8")
            self._git(repo, "add", "PKGBUILD", "README.md")
            self._git(repo, "commit", "-m", "init")

            # Branch 1: valid sha-only PR merge commit
            self._git(repo, "checkout", "-b", "pr-sha")
            pkgbuild.write_text(
                f"pkgname=ucc-rusted\npkgver=1.1.3\n_release_sha256='{SHA_B}'\n",
                encoding="utf-8",
            )
            self._git(repo, "add", "PKGBUILD")
            self._git(repo, "commit", "-m", "chore(pkgbuild): update _release_sha256")

            self._git(repo, "checkout", "main")
            self._git(repo, "merge", "--no-ff", "pr-sha", "-m", "merge pr-sha")
            self.assertTrue(detect_pkgbuild_sha_only("pull_request", repo))

            out_file = repo / "github_output.txt"
            out_file.write_text("prior=1\n", encoding="utf-8")
            stdout = io.StringIO()
            with contextlib.redirect_stdout(stdout):
                rc = main(
                    [
                        "--event-name",
                        "pull_request",
                        "--repo-root",
                        str(repo),
                        "--github-output",
                        str(out_file),
                    ]
                )
            self.assertEqual(rc, 0)
            self.assertEqual(stdout.getvalue(), "pkgbuild_sha_only=true\n")
            self.assertEqual(
                out_file.read_text(encoding="utf-8"),
                "prior=1\npkgbuild_sha_only=true\n",
            )

            # Non-PR event on the valid sha-only commit must still report false.
            out_file_push = repo / "github_output_push.txt"
            stdout_push = io.StringIO()
            with contextlib.redirect_stdout(stdout_push):
                rc_push = main(
                    [
                        "--event-name",
                        "push",
                        "--repo-root",
                        str(repo),
                        "--github-output",
                        str(out_file_push),
                    ]
                )
            self.assertEqual(rc_push, 0)
            self.assertEqual(stdout_push.getvalue(), "pkgbuild_sha_only=false\n")
            self.assertEqual(out_file_push.read_text(encoding="utf-8"), "pkgbuild_sha_only=false\n")

            # Branch 2: also modifies another field in PKGBUILD -> False
            self._git(repo, "checkout", "-b", "pr-pkgver")
            pkgbuild.write_text(
                f"pkgname=ucc-rusted\npkgver=1.1.4\n_release_sha256='{SHA_A}'\n",
                encoding="utf-8",
            )
            self._git(repo, "add", "PKGBUILD")
            self._git(repo, "commit", "-m", "bump pkgver and sha")

            self._git(repo, "checkout", "main")
            self._git(repo, "merge", "--no-ff", "pr-pkgver", "-m", "merge pr-pkgver")
            self.assertFalse(detect_pkgbuild_sha_only("pull_request", repo))

            out_file2 = repo / "github_output2.txt"
            stdout2 = io.StringIO()
            with contextlib.redirect_stdout(stdout2):
                rc2 = main(
                    [
                        "--event-name",
                        "pull_request",
                        "--repo-root",
                        str(repo),
                        "--github-output",
                        str(out_file2),
                    ]
                )
            self.assertEqual(rc2, 0)
            self.assertEqual(stdout2.getvalue(), "pkgbuild_sha_only=false\n")
            self.assertEqual(out_file2.read_text(encoding="utf-8"), "pkgbuild_sha_only=false\n")

    def test_polluted_git_env_vars_are_ignored(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = pathlib.Path(tmp)
            self._git(repo, "init", "-b", "main")
            self._git(repo, "config", "user.name", "Test")
            self._git(repo, "config", "user.email", "test@example.com")

            pkgbuild = repo / "PKGBUILD"
            pkgbuild.write_text(
                f"pkgname=ucc-rusted\npkgver=1.1.3\n_release_sha256='{SHA_A}'\n",
                encoding="utf-8",
            )
            self._git(repo, "add", "PKGBUILD")
            self._git(repo, "commit", "-m", "init")

            self._git(repo, "checkout", "-b", "pr-sha")
            pkgbuild.write_text(
                f"pkgname=ucc-rusted\npkgver=1.1.3\n_release_sha256='{SHA_B}'\n",
                encoding="utf-8",
            )
            self._git(repo, "add", "PKGBUILD")
            self._git(repo, "commit", "-m", "update sha")

            self._git(repo, "checkout", "main")
            self._git(repo, "merge", "--no-ff", "pr-sha", "-m", "merge pr-sha")

            polluted_env = {
                "GIT_DIR": str(repo / "nonexistent.git"),
                "GIT_WORK_TREE": str(repo / "nonexistent-worktree"),
                "GIT_CONFIG_PARAMETERS": "'core.bare=true' 'diff.noprefix=true'",
            }
            with mock.patch.dict(os.environ, polluted_env):
                self.assertTrue(detect_pkgbuild_sha_only("pull_request", repo))

    def test_mode_change_commit_returns_false(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = pathlib.Path(tmp)
            self._git(repo, "init", "-b", "main")
            self._git(repo, "config", "user.name", "Test")
            self._git(repo, "config", "user.email", "test@example.com")

            pkgbuild = repo / "PKGBUILD"
            pkgbuild.write_text(
                f"pkgname=ucc-rusted\npkgver=1.1.3\n_release_sha256='{SHA_A}'\n",
                encoding="utf-8",
            )
            self._git(repo, "add", "PKGBUILD")
            self._git(repo, "commit", "-m", "init")

            self._git(repo, "checkout", "-b", "pr-chmod")
            pkgbuild.write_text(
                f"pkgname=ucc-rusted\npkgver=1.1.3\n_release_sha256='{SHA_B}'\n",
                encoding="utf-8",
            )
            pkgbuild.chmod(0o755)
            self._git(repo, "add", "PKGBUILD")
            self._git(repo, "update-index", "--chmod=+x", "PKGBUILD")
            self._git(repo, "commit", "-m", "update sha and chmod +x")

            self._git(repo, "checkout", "main")
            self._git(repo, "merge", "--no-ff", "pr-chmod", "-m", "merge pr-chmod")
            raw = self._git(repo, "diff", "--raw", "HEAD^1", "HEAD", "--", "PKGBUILD")
            self.assertIn(":100644 100755 ", raw)
            self.assertFalse(detect_pkgbuild_sha_only("pull_request", repo))

    @unittest.skipIf(os.name == "nt", "requires POSIX symlink support")
    def test_symlink_commit_returns_false(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = pathlib.Path(tmp)
            self._git(repo, "init", "-b", "main")
            self._git(repo, "config", "user.name", "Test")
            self._git(repo, "config", "user.email", "test@example.com")

            pkgbuild = repo / "PKGBUILD"
            pkgbuild.write_text(
                f"pkgname=ucc-rusted\npkgver=1.1.3\n_release_sha256='{SHA_A}'\n",
                encoding="utf-8",
            )
            self._git(repo, "add", "PKGBUILD")
            self._git(repo, "commit", "-m", "init")

            # Regular file replaced with symlink (100644 -> 120000)
            self._git(repo, "checkout", "-b", "pr-symlink-replace")
            pkgbuild.unlink()
            pkgbuild.symlink_to(f"_release_sha256='{SHA_B}'")
            self._git(repo, "add", "PKGBUILD")
            self._git(repo, "commit", "-m", "replace PKGBUILD with symlink")

            self._git(repo, "checkout", "main")
            self._git(repo, "merge", "--no-ff", "pr-symlink-replace", "-m", "merge pr-symlink-replace")
            raw_replace = self._git(repo, "diff", "--raw", "HEAD^1", "HEAD", "--", "PKGBUILD")
            self.assertIn(":100644 120000 ", raw_replace)
            self.assertFalse(detect_pkgbuild_sha_only("pull_request", repo))

            # Symlink target modified (120000 -> 120000)
            self._git(repo, "checkout", "-b", "pr-symlink-modify")
            pkgbuild.unlink()
            pkgbuild.symlink_to(f"_release_sha256='{SHA_A}'")
            self._git(repo, "add", "PKGBUILD")
            self._git(repo, "commit", "-m", "modify PKGBUILD symlink target")

            self._git(repo, "checkout", "main")
            self._git(repo, "merge", "--no-ff", "pr-symlink-modify", "-m", "merge pr-symlink-modify")
            raw_modify = self._git(repo, "diff", "--raw", "HEAD^1", "HEAD", "--", "PKGBUILD")
            self.assertIn(":120000 120000 ", raw_modify)
            self.assertFalse(detect_pkgbuild_sha_only("pull_request", repo))

    def test_git_mv_pkgbuild_returns_false(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = pathlib.Path(tmp)
            self._git(repo, "init", "-b", "main")
            self._git(repo, "config", "user.name", "Test")
            self._git(repo, "config", "user.email", "test@example.com")

            header = (
                "pkgname=ucc-rusted\n"
                "pkgver=1.1.3\n"
                "pkgrel=1\n"
                "pkgdesc='Uniwill Control Center'\n"
                "arch=('x86_64')\n"
                "license=('GPL-3.0-or-later')\n"
            )
            pkgbuild = repo / "PKGBUILD"
            pkgbuild.write_text(f"{header}_release_sha256='{SHA_A}'\n", encoding="utf-8")
            self._git(repo, "add", "PKGBUILD")
            self._git(repo, "commit", "-m", "init")

            # Rename PKGBUILD into the other allowlisted path while updating _release_sha256.
            self._git(repo, "checkout", "-b", "pr-git-mv")
            dest = repo / "kernel/uwcc-rs/packaging/arch/PKGBUILD"
            dest.parent.mkdir(parents=True)
            self._git(repo, "mv", "PKGBUILD", "kernel/uwcc-rs/packaging/arch/PKGBUILD")
            dest.write_text(f"{header}_release_sha256='{SHA_B}'\n", encoding="utf-8")
            self._git(repo, "add", "kernel/uwcc-rs/packaging/arch/PKGBUILD")
            self._git(repo, "commit", "-m", "move PKGBUILD and update sha")

            self._git(repo, "checkout", "main")
            self._git(repo, "merge", "--no-ff", "pr-git-mv", "-m", "merge pr-git-mv")

            rename_status = self._git(repo, "diff", "--name-status", "-M", "HEAD^1", "HEAD")
            self.assertTrue(
                any(line.startswith("R") for line in rename_status.splitlines()),
                f"expected rename in git diff -M output, got: {rename_status!r}",
            )
            self.assertFalse(detect_pkgbuild_sha_only("pull_request", repo))

    def test_repo_root_subdirectory_and_option_like_base_ref(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = pathlib.Path(tmp)
            self._git(repo, "init", "-b", "main")
            self._git(repo, "config", "user.name", "Test")
            self._git(repo, "config", "user.email", "test@example.com")

            pkgbuild = repo / "PKGBUILD"
            pkgbuild.write_text(
                f"pkgname=ucc-rusted\npkgver=1.1.3\n_release_sha256='{SHA_A}'\n",
                encoding="utf-8",
            )
            subdir = repo / "nested" / "subdir"
            subdir.mkdir(parents=True)
            (subdir / "placeholder.txt").write_text("ok\n", encoding="utf-8")
            self._git(repo, "add", "PKGBUILD", "nested/subdir/placeholder.txt")
            self._git(repo, "commit", "-m", "init")

            self._git(repo, "checkout", "-b", "pr-sha")
            pkgbuild.write_text(
                f"pkgname=ucc-rusted\npkgver=1.1.3\n_release_sha256='{SHA_B}'\n",
                encoding="utf-8",
            )
            self._git(repo, "add", "PKGBUILD")
            self._git(repo, "commit", "-m", "update sha")

            self._git(repo, "checkout", "main")
            self._git(repo, "merge", "--no-ff", "pr-sha", "-m", "merge pr-sha")

            self.assertTrue(detect_pkgbuild_sha_only("pull_request", subdir))

            stdout = io.StringIO()
            with contextlib.redirect_stdout(stdout):
                rc = main(["--event-name", "pull_request", "--repo-root", str(subdir)])
            self.assertEqual(rc, 0)
            self.assertEqual(stdout.getvalue(), "pkgbuild_sha_only=true\n")

            self.assertFalse(detect_pkgbuild_sha_only("pull_request", repo, base_ref="--all"))
            self.assertFalse(detect_pkgbuild_sha_only("pull_request", repo, head_ref="--all"))

    def test_dkms_pkgbuild_sha_only_merge_commit_returns_true(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = pathlib.Path(tmp)
            self._git(repo, "init", "-b", "main")
            self._git(repo, "config", "user.name", "Test")
            self._git(repo, "config", "user.email", "test@example.com")

            dkms_pkgbuild = repo / "kernel/uwcc-rs/packaging/arch/PKGBUILD"
            dkms_pkgbuild.parent.mkdir(parents=True)
            dkms_pkgbuild.write_text(
                f"pkgname=uwcc-dkms\npkgver=1.1.3\n_release_sha256='{SHA_A}'\n",
                encoding="utf-8",
            )
            self._git(repo, "add", "kernel/uwcc-rs/packaging/arch/PKGBUILD")
            self._git(repo, "commit", "-m", "init")

            self._git(repo, "checkout", "-b", "pr-dkms-sha")
            dkms_pkgbuild.write_text(
                f"pkgname=uwcc-dkms\npkgver=1.1.3\n_release_sha256='{SHA_B}'\n",
                encoding="utf-8",
            )
            self._git(repo, "add", "kernel/uwcc-rs/packaging/arch/PKGBUILD")
            self._git(repo, "commit", "-m", "chore(pkgbuild): update dkms _release_sha256")

            self._git(repo, "checkout", "main")
            self._git(repo, "merge", "--no-ff", "pr-dkms-sha", "-m", "merge pr-dkms-sha")
            self.assertTrue(detect_pkgbuild_sha_only("pull_request", repo))

    def test_both_pkgbuilds_sha_only_merge_commit_returns_true(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = pathlib.Path(tmp)
            self._git(repo, "init", "-b", "main")
            self._git(repo, "config", "user.name", "Test")
            self._git(repo, "config", "user.email", "test@example.com")

            root_pkgbuild = repo / "PKGBUILD"
            root_pkgbuild.write_text(
                "pkgname=ucc-rusted\npkgver=1.1.3\n_release_sha256='SKIP'\n",
                encoding="utf-8",
            )
            dkms_pkgbuild = repo / "kernel/uwcc-rs/packaging/arch/PKGBUILD"
            dkms_pkgbuild.parent.mkdir(parents=True)
            dkms_pkgbuild.write_text(
                f"pkgname=uwcc-dkms\npkgver=1.1.3\n_release_sha256='{SHA_A}'\n",
                encoding="utf-8",
            )
            self._git(repo, "add", "PKGBUILD", "kernel/uwcc-rs/packaging/arch/PKGBUILD")
            self._git(repo, "commit", "-m", "init")

            self._git(repo, "checkout", "-b", "pr-both-sha")
            root_pkgbuild.write_text(
                f"pkgname=ucc-rusted\npkgver=1.1.3\n_release_sha256='{SHA_B}'\n",
                encoding="utf-8",
            )
            dkms_pkgbuild.write_text(
                f"pkgname=uwcc-dkms\npkgver=1.1.3\n_release_sha256='{SHA_B}'\n",
                encoding="utf-8",
            )
            self._git(repo, "add", "PKGBUILD", "kernel/uwcc-rs/packaging/arch/PKGBUILD")
            self._git(repo, "commit", "-m", "chore(pkgbuild): update both _release_sha256")

            self._git(repo, "checkout", "main")
            self._git(repo, "merge", "--no-ff", "pr-both-sha", "-m", "merge pr-both-sha")
            self.assertTrue(detect_pkgbuild_sha_only("pull_request", repo))

    def test_pkgbuild_and_readme_merge_commit_returns_false(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = pathlib.Path(tmp)
            self._git(repo, "init", "-b", "main")
            self._git(repo, "config", "user.name", "Test")
            self._git(repo, "config", "user.email", "test@example.com")

            pkgbuild = repo / "PKGBUILD"
            pkgbuild.write_text(
                f"pkgname=ucc-rusted\npkgver=1.1.3\n_release_sha256='{SHA_A}'\n",
                encoding="utf-8",
            )
            readme = repo / "README.md"
            readme.write_text("hello\n", encoding="utf-8")
            self._git(repo, "add", "PKGBUILD", "README.md")
            self._git(repo, "commit", "-m", "init")

            self._git(repo, "checkout", "-b", "pr-pkgbuild-readme")
            pkgbuild.write_text(
                f"pkgname=ucc-rusted\npkgver=1.1.3\n_release_sha256='{SHA_B}'\n",
                encoding="utf-8",
            )
            readme.write_text("hello world\n", encoding="utf-8")
            self._git(repo, "add", "PKGBUILD", "README.md")
            self._git(repo, "commit", "-m", "update sha and README")

            self._git(repo, "checkout", "main")
            self._git(repo, "merge", "--no-ff", "pr-pkgbuild-readme", "-m", "merge pr-pkgbuild-readme")
            self.assertFalse(detect_pkgbuild_sha_only("pull_request", repo))

    def test_stdin_script_invocation_via_python_dash(self) -> None:
        script_source = (REPO_ROOT / "scripts" / "check_pkgbuild_sha_only.py").read_text(
            encoding="utf-8"
        )
        with tempfile.TemporaryDirectory() as tmp:
            repo = pathlib.Path(tmp)
            self._git(repo, "init", "-b", "main")
            self._git(repo, "config", "user.name", "Test")
            self._git(repo, "config", "user.email", "test@example.com")

            pkgbuild = repo / "PKGBUILD"
            pkgbuild.write_text(
                f"pkgname=ucc-rusted\npkgver=1.1.3\n_release_sha256='{SHA_A}'\n",
                encoding="utf-8",
            )
            self._git(repo, "add", "PKGBUILD")
            self._git(repo, "commit", "-m", "init")

            self._git(repo, "checkout", "-b", "pr-sha")
            pkgbuild.write_text(
                f"pkgname=ucc-rusted\npkgver=1.1.3\n_release_sha256='{SHA_B}'\n",
                encoding="utf-8",
            )
            self._git(repo, "add", "PKGBUILD")
            self._git(repo, "commit", "-m", "update sha")

            self._git(repo, "checkout", "main")
            self._git(repo, "merge", "--no-ff", "pr-sha", "-m", "merge pr-sha")

            out_file = repo / "github_output.txt"
            proc = subprocess.run(
                [
                    sys.executable,
                    "-",
                    "--event-name",
                    "pull_request",
                    "--repo-root",
                    str(repo),
                    "--github-output",
                    str(out_file),
                ],
                input=script_source,
                text=True,
                capture_output=True,
                check=True,
                timeout=30,
            )
            self.assertEqual(proc.stdout, "pkgbuild_sha_only=true\n")
            self.assertEqual(out_file.read_text(encoding="utf-8"), "pkgbuild_sha_only=true\n")

            proc_push = subprocess.run(
                [
                    sys.executable,
                    "-",
                    "--event-name",
                    "push",
                    "--repo-root",
                    str(repo),
                ],
                input=script_source,
                text=True,
                capture_output=True,
                check=True,
                timeout=30,
            )
            self.assertEqual(proc_push.stdout, "pkgbuild_sha_only=false\n")


    @unittest.skipIf(os.name == "nt", "POSIX O_NOFOLLOW/O_NONBLOCK/FIFO semantics")
    def test_github_output_rejects_symlink_fifo_dir_and_devnull(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            target = root / "real.txt"
            target.write_text("orig\n", encoding="utf-8")
            sym = root / "sym_out.txt"
            sym.symlink_to(target)
            fifo = root / "out.fifo"
            os.mkfifo(fifo)
            sub_dir = root / "out_dir"
            sub_dir.mkdir()

            for bad_path in (sym, fifo, sub_dir, pathlib.Path("/dev/null")):
                with self.assertRaises(OSError, msg=f"expected OSError for {bad_path}"):
                    main(
                        [
                            "--event-name",
                            "push",
                            "--github-output",
                            str(bad_path),
                        ]
                    )
            self.assertEqual(target.read_text(encoding="utf-8"), "orig\n")

if __name__ == "__main__":
    unittest.main()
