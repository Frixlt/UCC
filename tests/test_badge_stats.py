#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Regression tests for scripts/badge_stats.py."""

from __future__ import annotations

import contextlib
import functools
import io
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

REPO_ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO_ROOT / "scripts"))

import badge_stats  # noqa: E402


@functools.lru_cache(maxsize=1)
def _cached_live_scan_repo() -> tuple[int, str, dict]:
    with tempfile.TemporaryDirectory() as tmp:
        out_path = Path(tmp) / "repo.json"
        rc = badge_stats.main(
            ["scan-repo", "--repo-root", str(REPO_ROOT), "--out", str(out_path)]
        )
        raw = out_path.read_text(encoding="utf-8") if out_path.exists() else ""
        parsed = json.loads(raw) if raw else {}
        return rc, raw, parsed


class RustLogParserTests(unittest.TestCase):
    def test_sums_multiple_suites_and_tracks_ignored(self) -> None:
        log = """
running 42 tests
test result: ok. 40 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out; finished in 0.12s

running 100 tests
\x1b[32mtest result: ok. 99 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 1.05s\x1b[0m

Doc-tests ucc_core
test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.40s
"""
        stats = badge_stats.parse_rust_test_log(log)
        self.assertEqual(stats.passed, 142)
        self.assertEqual(stats.failed, 0)
        self.assertEqual(stats.ignored, 3)
        self.assertEqual(stats.suites, 3)

    def test_rejects_failed_suite_by_default(self) -> None:
        log = """
test result: ok. 10 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out
test result: FAILED. 4 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out
"""
        with self.assertRaises(ValueError):
            badge_stats.parse_rust_test_log(log)

        stats = badge_stats.parse_rust_test_log(log, require_passing=False)
        self.assertEqual(stats.passed, 14)
        self.assertEqual(stats.failed, 1)

    def test_rejects_empty_or_zero_passed_log(self) -> None:
        with self.assertRaises(ValueError):
            badge_stats.parse_rust_test_log("compiling ucc-core v1.0.0-rc1\n")

        with self.assertRaises(ValueError):
            badge_stats.parse_rust_test_log(
                "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n"
            )

    def test_rejects_failed_status_even_with_zero_failed_count(self) -> None:
        log = "test result: FAILED. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n"
        with self.assertRaisesRegex(ValueError, "reported failures"):
            badge_stats.parse_rust_test_log(log)

        stats = badge_stats.parse_rust_test_log(log, require_passing=False)
        self.assertEqual(stats.passed, 5)
        self.assertEqual(stats.failed, 0)
        self.assertEqual(stats.suites, 1)


class CTestJunitParserTests(unittest.TestCase):
    def test_parses_single_testsuite_with_skipped(self) -> None:
        xml = """<?xml version="1.0" encoding="UTF-8"?>
<testsuite name="(empty)" tests="4" failures="0" disabled="1" skipped="1" time="3.2">
  <testcase name="test_a" classname="test_a" time="0.1" status="run"/>
  <testcase name="test_b" classname="test_b" time="0.2" status="run"/>
  <testcase name="test_c" classname="test_c" time="0.0" status="notrun"><skipped/></testcase>
  <testcase name="test_d" classname="test_d" time="0.0" status="disabled"/>
</testsuite>
"""
        stats = badge_stats.parse_ctest_junit(xml)
        self.assertEqual(stats.passed, 2)
        self.assertEqual(stats.failed, 0)
        self.assertEqual(stats.skipped, 2)
        self.assertEqual(stats.total, 4)

    def test_parses_testsuites_wrapper_and_detects_failure(self) -> None:
        xml = """<?xml version="1.0" encoding="UTF-8"?>
<testsuites>
  <testsuite name="suite1" tests="2" failures="1">
    <testcase name="t1" status="run"/>
    <testcase name="t2" status="fail"><failure message="boom"/></testcase>
  </testsuite>
</testsuites>
"""
        with self.assertRaises(ValueError):
            badge_stats.parse_ctest_junit(xml)

        stats = badge_stats.parse_ctest_junit(xml, require_passing=False)
        self.assertEqual(stats.passed, 1)
        self.assertEqual(stats.failed, 1)
        self.assertEqual(stats.skipped, 0)

    def test_rejects_invalid_or_empty_junit(self) -> None:
        with self.assertRaises(ValueError):
            badge_stats.parse_ctest_junit("<not-xml")
        with self.assertRaises(ValueError):
            badge_stats.parse_ctest_junit("<testsuite name='empty' tests='0'/>")
        with self.assertRaisesRegex(ValueError, "Unexpected JUnit XML root element"):
            badge_stats.parse_ctest_junit("<results><testcase name='t1'/></results>")

    def test_error_element_and_all_skipped_suite(self) -> None:
        error_xml = """<?xml version="1.0" encoding="UTF-8"?>
<testsuite name="err" tests="2">
  <testcase name="t1" status="run"/>
  <testcase name="t2" status="run"><error message="segfault"/></testcase>
</testsuite>
"""
        with self.assertRaisesRegex(ValueError, "reported failures"):
            badge_stats.parse_ctest_junit(error_xml)
        err_stats = badge_stats.parse_ctest_junit(error_xml, require_passing=False)
        self.assertEqual(err_stats.passed, 1)
        self.assertEqual(err_stats.failed, 1)
        self.assertEqual(err_stats.skipped, 0)
        self.assertEqual(err_stats.total, 2)

        all_skipped_xml = """<?xml version="1.0" encoding="UTF-8"?>
<testsuite name="skipped_only" tests="2">
  <testcase name="t1" status="notrun"><skipped/></testcase>
  <testcase name="t2" status="disabled"/>
</testsuite>
"""
        with self.assertRaisesRegex(ValueError, "0 passed tests"):
            badge_stats.parse_ctest_junit(all_skipped_xml)
        skipped_stats = badge_stats.parse_ctest_junit(all_skipped_xml, require_passing=False)
        self.assertEqual(skipped_stats.passed, 0)
        self.assertEqual(skipped_stats.failed, 0)
        self.assertEqual(skipped_stats.skipped, 2)
        self.assertEqual(skipped_stats.total, 2)


class DbusAndSpdxTests(unittest.TestCase):
    def test_dbus_parser_excludes_tests_and_comments(self) -> None:
        sample = """
            // #[zbus(signal)]
            // #[zbus(name = "CommentedOut")]
            #[zbus(signal)]
            async fn profile_changed();
            #[zbus(name = "GetDeviceName")]
            async fn get_device_name(&self) -> String { String::new() }
            #[zbus(name = "HasTemporaryFanCurves")]
            async fn has_temp(&self) -> bool { false }

            #[cfg(test)]
            mod tests {
                // #[zbus(name = "FakeTestMethod")]
                #[zbus(name = "FakeTestMethod")]
                fn fake() {}
            }
        """
        stats = badge_stats.parse_dbus_interface(sample)
        self.assertEqual(stats.methods, 2)
        self.assertEqual(stats.signals, 1)

    def test_strip_rust_comments_handles_raw_strings_and_char_literals(self) -> None:
        sample = r"""
            fn helpers<'a>(s: &'a str) -> &'a str {
                let raw1 = r"// not a comment"; // real line comment
                let raw2 = r#"// still not /* a comment */ "#; /* real block */
                let raw3 = br#"/* keep */"#;
                let raw4 = cr##"keep "# // inside"##;
                let q = '"'; // #[zbus(name = "CommentedAfterChar")]
                let bq = b'"'; /* #[zbus(signal)] */
                let esc = '\''; // #[zbus(name = "CommentedAfterEscapedQuote")]
                let hex_q = '\x22'; // #[zbus(name = "CommentedAfterHexQuote")]
                let uni_q = '\u{22}'; // #[zbus(name = "CommentedAfterUniQuote")]
                s
            }
            #[zbus(signal)]
            async fn active_signal();
            #[zbus(name = "RealMethod")]
            async fn real_method(&self) -> String {
                let _ = r#"// keep raw inside method "#;
                String::new()
            }
        """
        cleaned = badge_stats._clean_rust_for_zbus(sample)
        self.assertIn('let raw1 = "";', cleaned)
        self.assertIn('let raw2 = "";', cleaned)
        self.assertIn('let raw3 = "";', cleaned)
        self.assertIn('let raw4 = "";', cleaned)
        self.assertIn("let q = '\"';", cleaned)
        self.assertIn("let bq = b'\"';", cleaned)
        self.assertIn(r"let esc = '\'';", cleaned)
        self.assertIn(r"let hex_q = '\x22';", cleaned)
        self.assertIn(r"let uni_q = '\u{22}';", cleaned)
        self.assertIn('#[zbus(signal)]', cleaned)
        self.assertIn('#[zbus(name = "RealMethod")]', cleaned)
        self.assertNotIn("real line comment", cleaned)
        self.assertNotIn("real block", cleaned)
        self.assertNotIn("CommentedAfterChar", cleaned)
        self.assertNotIn("CommentedAfterEscapedQuote", cleaned)
        self.assertNotIn("CommentedAfterHexQuote", cleaned)
        self.assertNotIn("CommentedAfterUniQuote", cleaned)

        stats = badge_stats.parse_dbus_interface(sample)
        self.assertEqual(stats.methods, 1)
        self.assertEqual(stats.signals, 1)

    def test_dbus_parser_ignores_string_literals_and_properties(self) -> None:
        sample = r"""
            #[zbus(signal)]
            async fn active_signal();

            #[zbus(property)]
            async fn read_only_prop(&self) -> u32 { 0 }

            #[zbus(property, name = "CustomPropName")]
            async fn named_prop(&self) -> u32 { 0 }

            #[zbus(name = "GetProperty")]
            async fn get_property(&self) -> String {
                let fake_attr = "#[zbus(name = \"FakeMethodInString\")]";
                let fake_sig = r#"#[zbus(signal)]"#;
                let fake_cfg = "#[cfg(test)]";
                let fake_raw_cfg = br#"#[cfg(test)] #[zbus(name = "FakeRawMethod")]"#;
                let _ = (fake_attr, fake_sig, fake_cfg, fake_raw_cfg);
                String::new()
            }

            #[zbus(name = "MethodAfterCfgString")]
            async fn method_after_cfg_string(&self) -> bool { true }

            #[cfg(test)]
            mod tests {
                #[zbus(name = "RealTestMethodIgnored")]
                fn ignored() {}
            }
        """
        stats = badge_stats.parse_dbus_interface(sample)
        self.assertEqual(stats.methods, 2)
        self.assertEqual(stats.signals, 1)

    def test_dbus_parser_duplicate_methods_and_zero_counts(self) -> None:
        dup_sample = """
            #[zbus(signal)]
            async fn active_signal();
            #[zbus(name = "GetValue")]
            async fn get_value_a(&self) -> u32 { 0 }
            #[zbus(name = "GetValue")]
            async fn get_value_b(&self) -> u32 { 1 }
        """
        with self.assertRaisesRegex(ValueError, "Duplicate D-Bus method names"):
            badge_stats.parse_dbus_interface(dup_sample)

        zero_methods = """
            #[zbus(signal)]
            async fn only_signal();
        """
        with self.assertRaisesRegex(ValueError, "Unexpected D-Bus API counts"):
            badge_stats.parse_dbus_interface(zero_methods)

        zero_signals = """
            #[zbus(name = "OnlyMethod")]
            async fn only_method(&self) -> u32 { 0 }
        """
        with self.assertRaisesRegex(ValueError, "Unexpected D-Bus API counts"):
            badge_stats.parse_dbus_interface(zero_signals)

    def test_dbus_parser_named_signal_and_nested_block_comments(self) -> None:
        sample = """
            /* outer comment
               /* nested comment
                  #[zbus(name = "NestedCommentMethod")]
                  #[zbus(signal, name = "NestedCommentSignal")]
               */
               still inside outer comment
               #[zbus(name = "OuterCommentMethod")]
               #[zbus(signal)]
            */
            #[zbus(signal, name = "CustomProfileChanged")]
            async fn profile_changed();
            #[zbus(signal)]
            async fn plain_signal();
            #[zbus(name = "GetStatus")]
            async fn get_status(&self) -> String { String::new() }
        """
        stats = badge_stats.parse_dbus_interface(sample)
        self.assertEqual(stats.methods, 1)
        self.assertEqual(stats.signals, 2)

    def test_scan_spdx_coverage_isolated_git_repo(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_repo = Path(tmp) / "repo"
            tmp_repo.mkdir()
            clean_env = {
                k: v for k, v in os.environ.items() if not k.startswith("GIT_")
            }
            clean_env.update(
                {
                    "GIT_CONFIG_GLOBAL": os.devnull,
                    "GIT_CONFIG_NOSYSTEM": "1",
                    "GIT_TERMINAL_PROMPT": "0",
                }
            )
            subprocess.run(
                ["git", "-C", str(tmp_repo), "init", "-q"],
                check=True,
                env=clean_env,
            )

            (tmp_repo / "src").mkdir()
            (tmp_repo / "src" / "ok.rs").write_text(
                "// SPDX-License-Identifier: GPL-3.0-or-later\nfn ok() {}\n",
                encoding="utf-8",
            )
            (tmp_repo / "CMakeLists.txt").write_text(
                "# SPDX-License-Identifier: GPL-3.0-or-later\nproject(ucc)\n",
                encoding="utf-8",
            )
            (tmp_repo / "src" / "missing.py").write_text(
                "print('missing header')\n",
                encoding="utf-8",
            )
            (tmp_repo / "uccd" / "3rdparty").mkdir(parents=True)
            (tmp_repo / "uccd" / "3rdparty" / "vendor.c").write_text(
                "int vendor(void) { return 0; }\n",
                encoding="utf-8",
            )
            (tmp_repo / "third_party" / "softbuffer").mkdir(parents=True)
            (tmp_repo / "third_party" / "softbuffer" / "vendor.rs").write_text(
                "pub fn vendor() {}\n",
                encoding="utf-8",
            )
            (tmp_repo / "docs").mkdir()
            (tmp_repo / "docs" / "gen.py").write_text(
                "print('excluded prefix')\n",
                encoding="utf-8",
            )
            (tmp_repo / "README.md").write_text("# readme\n", encoding="utf-8")
            git_add_files = [
                "src/ok.rs",
                "CMakeLists.txt",
                "src/missing.py",
                "uccd/3rdparty/vendor.c",
                "third_party/softbuffer/vendor.rs",
                "docs/gen.py",
                "README.md",
            ]
            if os.name != "nt":
                os.symlink("missing.py", tmp_repo / "src" / "link.rs")
                git_add_files.append("src/link.rs")

            subprocess.run(
                [
                    "git",
                    "-C",
                    str(tmp_repo),
                    "add",
                    *git_add_files,
                ],
                check=True,
                env=clean_env,
            )

            with self.assertRaisesRegex(ValueError, "src/missing.py"):
                badge_stats.scan_spdx_coverage(tmp_repo, require_full=True)

            stats = badge_stats.scan_spdx_coverage(tmp_repo, require_full=False)
            self.assertEqual(stats.total, 3)
            self.assertEqual(stats.covered, 2)
            self.assertEqual(stats.missing, ("src/missing.py",))

            non_git = Path(tmp) / "not_a_repo"
            non_git.mkdir()
            with self.assertRaises(ValueError):
                badge_stats.scan_spdx_coverage(non_git, require_full=False)

    def test_scan_spdx_coverage_late_header_and_zero_eligible_files(self) -> None:
        clean_env = {
            k: v for k, v in os.environ.items() if not k.startswith("GIT_")
        }
        clean_env.update(
            {
                "GIT_CONFIG_GLOBAL": os.devnull,
                "GIT_CONFIG_NOSYSTEM": "1",
                "GIT_TERMINAL_PROMPT": "0",
            }
        )
        with tempfile.TemporaryDirectory() as tmp:
            late_repo = Path(tmp) / "late_repo"
            late_repo.mkdir()
            subprocess.run(["git", "-C", str(late_repo), "init", "-q"], check=True, env=clean_env)
            (late_repo / "line10.py").write_text(
                "\n" * 9 + "# SPDX-License-Identifier: GPL-3.0-or-later\n",
                encoding="utf-8",
            )
            (late_repo / "line11.py").write_text(
                "\n" * 10 + "# SPDX-License-Identifier: GPL-3.0-or-later\n",
                encoding="utf-8",
            )
            subprocess.run(
                ["git", "-C", str(late_repo), "add", "line10.py", "line11.py"],
                check=True,
                env=clean_env,
            )
            with self.assertRaisesRegex(ValueError, "line11.py"):
                badge_stats.scan_spdx_coverage(late_repo, require_full=True)
            stats = badge_stats.scan_spdx_coverage(late_repo, require_full=False)
            self.assertEqual(stats.total, 2)
            self.assertEqual(stats.covered, 1)
            self.assertEqual(stats.missing, ("line11.py",))

            empty_repo = Path(tmp) / "empty_repo"
            empty_repo.mkdir()
            subprocess.run(["git", "-C", str(empty_repo), "init", "-q"], check=True, env=clean_env)
            (empty_repo / "README.md").write_text("# docs only\n", encoding="utf-8")
            subprocess.run(
                ["git", "-C", str(empty_repo), "add", "README.md"],
                check=True,
                env=clean_env,
            )
            with self.assertRaisesRegex(ValueError, "No eligible source files"):
                badge_stats.scan_spdx_coverage(empty_repo, require_full=False)

    def test_live_repo_dbus_and_spdx(self) -> None:
        if (REPO_ROOT / ".git").exists():
            rc, _raw, data = _cached_live_scan_repo()
            self.assertEqual(rc, 0)
            self.assertGreaterEqual(data["dbus"]["methods"], 130)
            self.assertGreaterEqual(data["dbus"]["signals"], 7)
            self.assertGreater(data["spdx"]["total"], 300)
            self.assertEqual(data["spdx"]["covered"], data["spdx"]["total"])
            self.assertEqual(data["spdx"]["formatted_percent"], "100%")
        else:
            interface_text = (REPO_ROOT / "crates/ucc-dbus/src/interface.rs").read_text(encoding="utf-8")
            dbus = badge_stats.parse_dbus_interface(interface_text)
            self.assertGreaterEqual(dbus.methods, 130)
            self.assertGreaterEqual(dbus.signals, 7)


class BadgeGenerationAndFreshnessTests(unittest.TestCase):
    def test_endpoint_badge_formats(self) -> None:
        tests_badge = badge_stats.build_tests_badge(
            badge_stats.RustTestStats(passed=1194, failed=0, ignored=3, suites=18),
            badge_stats.CTestStats(passed=25, failed=0, skipped=0, total=25),
        )
        self.assertEqual(
            tests_badge,
            {
                "schemaVersion": 1,
                "label": "tests",
                "message": "1194 Rust · 25 CTest",
                "color": "brightgreen",
            },
        )

        dbus_badge = badge_stats.build_dbus_badge(
            badge_stats.DbusApiStats(methods=130, signals=7)
        )
        self.assertEqual(
            dbus_badge,
            {
                "schemaVersion": 1,
                "label": "D-Bus API",
                "message": "130 methods · 7 signals",
                "color": "blueviolet",
            },
        )

        spdx_badge = badge_stats.build_spdx_badge(
            badge_stats.SpdxStats(covered=392, total=392, missing=())
        )
        self.assertEqual(
            spdx_badge,
            {
                "schemaVersion": 1,
                "label": "SPDX",
                "message": "100%",
                "color": "brightgreen",
            },
        )

    def test_spdx_formatted_percent_caps_incomplete_coverage_at_99_9(self) -> None:
        near_full = badge_stats.SpdxStats(covered=9999, total=10000, missing=("foo.rs",))
        self.assertEqual(near_full.formatted_percent, "99.9%")
        badge = badge_stats.build_spdx_badge(near_full)
        self.assertEqual(badge["message"], "99.9%")
        self.assertEqual(badge["color"], "yellow")

        full = badge_stats.SpdxStats(covered=10000, total=10000, missing=())
        self.assertEqual(full.formatted_percent, "100%")

        empty = badge_stats.SpdxStats(covered=0, total=0, missing=())
        self.assertEqual(empty.formatted_percent, "0.0%")

    def test_red_badge_colors_and_json_file_mode_0644(self) -> None:
        rust_fail_badge = badge_stats.build_tests_badge(
            badge_stats.RustTestStats(passed=10, failed=1, ignored=0, suites=1),
            badge_stats.CTestStats(passed=5, failed=0, skipped=0, total=5),
        )
        self.assertEqual(rust_fail_badge["color"], "red")

        ctest_fail_badge = badge_stats.build_tests_badge(
            badge_stats.RustTestStats(passed=10, failed=0, ignored=0, suites=1),
            badge_stats.CTestStats(passed=4, failed=1, skipped=0, total=5),
        )
        self.assertEqual(ctest_fail_badge["color"], "red")

        low_spdx_badge = badge_stats.build_spdx_badge(
            badge_stats.SpdxStats(covered=9, total=10, missing=("a.rs",))
        )
        self.assertEqual(low_spdx_badge["message"], "90.0%")
        self.assertEqual(low_spdx_badge["color"], "red")

        zero_spdx_badge = badge_stats.build_spdx_badge(
            badge_stats.SpdxStats(covered=0, total=0, missing=())
        )
        self.assertEqual(zero_spdx_badge["color"], "red")

        with tempfile.TemporaryDirectory() as tmp:
            json_path = Path(tmp) / "badge.json"
            badge_stats._write_json(json_path, low_spdx_badge)
            if os.name != "nt":
                self.assertEqual(stat.S_IMODE(json_path.stat().st_mode), 0o644)

    def test_check_freshness_cli_missing_existing_meta(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            missing_meta = Path(tmp) / "does-not-exist.json"
            rc = badge_stats.main(
                [
                    "check-freshness",
                    "--existing-meta",
                    str(missing_meta),
                    "--commit-sha",
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "--commit-timestamp",
                    "1700000500",
                    "--run-number",
                    "1",
                ]
            )
            self.assertEqual(rc, 0)

    def test_staleness_guard_blocks_older_runs_and_commits(self) -> None:
        existing = {
            "commit_sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "commit_timestamp": 1700000200,
            "run_number": 50,
        }

        stale, _ = badge_stats.is_stale_publish(
            existing,
            commit_timestamp=1700000100,
            commit_sha="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            run_number=51,
        )
        self.assertTrue(stale)

        stale_same_commit_old_run, _ = badge_stats.is_stale_publish(
            existing,
            commit_timestamp=1700000200,
            commit_sha="bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            run_number=49,
        )
        self.assertTrue(stale_same_commit_old_run)

        stale_ancestor, _ = badge_stats.is_stale_publish(
            existing,
            commit_timestamp=1700000200,
            commit_sha="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            run_number=55,
            existing_is_descendant=True,
        )
        self.assertTrue(stale_ancestor)

        fresh, _ = badge_stats.is_stale_publish(
            existing,
            commit_timestamp=1700000300,
            commit_sha="cccccccccccccccccccccccccccccccccccccccc",
            run_number=51,
        )
        self.assertFalse(fresh)

    def test_staleness_guard_same_sha_ignores_timestamp_and_uses_run_number(self) -> None:
        existing = {
            "commit_sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "commit_timestamp": 1700000200,
            "run_number": 50,
        }

        # Same SHA with newer timestamp but older run_number must still be stale.
        stale_older_run, _ = badge_stats.is_stale_publish(
            existing,
            commit_timestamp=1700000999,
            commit_sha="BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB",
            run_number=49,
        )
        self.assertTrue(stale_older_run)

        # Same SHA with older timestamp but newer/equal run_number must be fresh.
        fresh_newer_run, _ = badge_stats.is_stale_publish(
            existing,
            commit_timestamp=1700000001,
            commit_sha="bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            run_number=51,
        )
        self.assertFalse(fresh_newer_run)

        fresh_equal_run, _ = badge_stats.is_stale_publish(
            existing,
            commit_timestamp=1700000001,
            commit_sha="bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            run_number=50,
        )
        self.assertFalse(fresh_equal_run)

    def test_staleness_guard_equal_timestamp_uses_run_number_tiebreaker(self) -> None:
        existing = {
            "commit_sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "commit_timestamp": 1700000200,
            "run_number": 50,
        }

        # Different commit with equal timestamp and lower run_number -> stale
        stale_lower_run, reason = badge_stats.is_stale_publish(
            existing,
            commit_timestamp=1700000200,
            commit_sha="cccccccccccccccccccccccccccccccccccccccc",
            run_number=49,
        )
        self.assertTrue(stale_lower_run)
        self.assertIn("49", reason)

        # Different commit with equal timestamp and equal/higher run_number -> fresh
        fresh_equal_run, _ = badge_stats.is_stale_publish(
            existing,
            commit_timestamp=1700000200,
            commit_sha="cccccccccccccccccccccccccccccccccccccccc",
            run_number=50,
        )
        self.assertFalse(fresh_equal_run)

        fresh_higher_run, _ = badge_stats.is_stale_publish(
            existing,
            commit_timestamp=1700000200,
            commit_sha="cccccccccccccccccccccccccccccccccccccccc",
            run_number=51,
        )
        self.assertFalse(fresh_higher_run)

    def test_freshness_normalizes_sha_case_and_short_commits(self) -> None:
        existing = {
            "commit_sha": "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB",
            "commit_timestamp": 1700000200,
            "run_number": 50,
        }
        stale_mixed_case, _ = badge_stats.is_stale_publish(
            existing,
            commit_timestamp=1700000200,
            commit_sha="bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            run_number=49,
        )
        self.assertTrue(stale_mixed_case)

        not_descendant_same_sha, _ = badge_stats.is_stale_publish(
            existing,
            commit_timestamp=1700000200,
            commit_sha="bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            run_number=50,
            existing_is_descendant=True,
        )
        self.assertFalse(not_descendant_same_sha)

        with tempfile.TemporaryDirectory() as tmp:
            tmp_repo = Path(tmp) / "repo"
            tmp_repo.mkdir()
            clean_env = {
                k: v for k, v in os.environ.items() if not k.startswith("GIT_")
            }
            clean_env.update(
                {
                    "GIT_CONFIG_GLOBAL": os.devnull,
                    "GIT_CONFIG_NOSYSTEM": "1",
                    "GIT_TERMINAL_PROMPT": "0",
                }
            )
            subprocess.run(
                ["git", "-C", str(tmp_repo), "init", "-q"],
                check=True,
                env=clean_env,
            )
            subprocess.run(
                ["git", "-C", str(tmp_repo), "config", "user.name", "UCC Test"],
                check=True,
                env=clean_env,
            )
            subprocess.run(
                [
                    "git",
                    "-C",
                    str(tmp_repo),
                    "config",
                    "user.email",
                    "ucc-test@example.invalid",
                ],
                check=True,
                env=clean_env,
            )
            (tmp_repo / "file.txt").write_text("v1\n", encoding="utf-8")
            subprocess.run(
                ["git", "-C", str(tmp_repo), "add", "file.txt"],
                check=True,
                env=clean_env,
            )
            subprocess.run(
                [
                    "git",
                    "-C",
                    str(tmp_repo),
                    "commit",
                    "-q",
                    "--no-gpg-sign",
                    "-m",
                    "parent",
                ],
                check=True,
                env=clean_env,
            )
            parent_sha = subprocess.check_output(
                ["git", "-C", str(tmp_repo), "rev-parse", "HEAD"],
                text=True,
                env=clean_env,
            ).strip()
            (tmp_repo / "file.txt").write_text("v2\n", encoding="utf-8")
            subprocess.run(
                ["git", "-C", str(tmp_repo), "add", "file.txt"],
                check=True,
                env=clean_env,
            )
            subprocess.run(
                [
                    "git",
                    "-C",
                    str(tmp_repo),
                    "commit",
                    "-q",
                    "--no-gpg-sign",
                    "-m",
                    "head",
                ],
                check=True,
                env=clean_env,
            )
            head_sha = subprocess.check_output(
                ["git", "-C", str(tmp_repo), "rev-parse", "HEAD"],
                text=True,
                env=clean_env,
            ).strip()

            meta_path = Path(tmp) / "meta.json"
            meta_path.write_text(
                json.dumps(
                    {
                        "commit_sha": head_sha[:10].upper(),
                        "commit_timestamp": 1700000500,
                        "run_number": 20,
                    }
                )
                + "\n",
                encoding="utf-8",
            )
            # Same commit (short uppercase vs full lowercase), older run -> stale
            self.assertEqual(
                badge_stats.main(
                    [
                        "check-freshness",
                        "--existing-meta",
                        str(meta_path),
                        "--repo-root",
                        str(tmp_repo),
                        "--commit-sha",
                        head_sha.lower(),
                        "--commit-timestamp",
                        "1700000500",
                        "--run-number",
                        "19",
                    ]
                ),
                badge_stats.EXIT_STALE,
            )
            # Same commit (short uppercase vs full lowercase), newer run -> fresh
            self.assertEqual(
                badge_stats.main(
                    [
                        "check-freshness",
                        "--existing-meta",
                        str(meta_path),
                        "--repo-root",
                        str(tmp_repo),
                        "--commit-sha",
                        head_sha.lower(),
                        "--commit-timestamp",
                        "1700000500",
                        "--run-number",
                        "21",
                    ]
                ),
                0,
            )
            # Ancestor commit (parent) against HEAD -> stale even with newer timestamp
            self.assertEqual(
                badge_stats.main(
                    [
                        "check-freshness",
                        "--existing-meta",
                        str(meta_path),
                        "--repo-root",
                        str(tmp_repo),
                        "--commit-sha",
                        parent_sha[:10].upper(),
                        "--commit-timestamp",
                        "1700000900",
                        "--run-number",
                        "99",
                    ]
                ),
                badge_stats.EXIT_STALE,
            )

            # Descendant commit (HEAD) against parent with smaller timestamp (clock skew) -> NOT stale
            meta_path.write_text(
                json.dumps(
                    {
                        "commit_sha": parent_sha[:10].upper(),
                        "commit_timestamp": 1700000900,
                        "run_number": 50,
                    }
                )
                + "\n",
                encoding="utf-8",
            )
            self.assertEqual(
                badge_stats.main(
                    [
                        "check-freshness",
                        "--existing-meta",
                        str(meta_path),
                        "--repo-root",
                        str(tmp_repo),
                        "--commit-sha",
                        head_sha.lower(),
                        "--commit-timestamp",
                        "1700000100",
                        "--run-number",
                        "10",
                    ]
                ),
                0,
            )

    def test_cli_end_to_end_generate_and_freshness(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            rust_log = tmp_dir / "rust.log"
            rust_log.write_text(
                "test result: ok. 1194 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out\n",
                encoding="utf-8",
            )
            ctest_xml = tmp_dir / "ctest.xml"
            cases = "\n".join(
                f'  <testcase name="t{i}" status="run"/>' for i in range(25)
            )
            ctest_xml.write_text(
                f'<testsuite name="ucc" tests="25" failures="0">\n{cases}\n</testsuite>\n',
                encoding="utf-8",
            )

            rust_json = tmp_dir / "rust.json"
            ctest_json = tmp_dir / "ctest.json"
            repo_json = tmp_dir / "repo.json"
            out_dir = tmp_dir / "badges"

            self.assertEqual(
                badge_stats.main(["parse-rust", "--log", str(rust_log), "--out", str(rust_json)]),
                0,
            )
            self.assertEqual(
                badge_stats.main(
                    ["parse-ctest", "--junit", str(ctest_xml), "--out", str(ctest_json)]
                ),
                0,
            )
            if (REPO_ROOT / ".git").exists():
                rc, raw_repo, _parsed = _cached_live_scan_repo()
                self.assertEqual(rc, 0)
                repo_json.write_text(raw_repo, encoding="utf-8")
            else:
                repo_json.write_text(
                    json.dumps(
                        {
                            "dbus": {"methods": 130, "signals": 7},
                            "spdx": {
                                "covered": 10,
                                "total": 10,
                                "percent": 100.0,
                                "formatted_percent": "100%",
                                "missing_count": 0,
                            },
                        }
                    )
                    + "\n",
                    encoding="utf-8",
                )
            self.assertEqual(
                badge_stats.main(
                    [
                        "generate",
                        "--rust-stats",
                        str(rust_json),
                        "--ctest-stats",
                        str(ctest_json),
                        "--repo-stats",
                        str(repo_json),
                        "--out-dir",
                        str(out_dir),
                        "--commit-sha",
                        "1111111111111111111111111111111111111111",
                        "--commit-timestamp",
                        "1700000500",
                        "--run-id",
                        "999",
                        "--run-number",
                        "12",
                    ]
                ),
                0,
            )

            if os.name != "nt":
                for name in ("tests.json", "dbus.json", "spdx.json", "meta.json"):
                    self.assertEqual(stat.S_IMODE((out_dir / name).stat().st_mode), 0o644)

            tests_payload = json.loads((out_dir / "tests.json").read_text(encoding="utf-8"))
            self.assertEqual(tests_payload["message"], "1194 Rust · 25 CTest")

            # Stale candidate returns EXIT_STALE (10, distinct from argparse exit code 2)
            self.assertEqual(badge_stats.EXIT_STALE, 10)
            self.assertEqual(
                badge_stats.main(
                    [
                        "check-freshness",
                        "--existing-meta",
                        str(out_dir / "meta.json"),
                        "--commit-sha",
                        "0000000000000000000000000000000000000000",
                        "--commit-timestamp",
                        "1700000400",
                        "--run-number",
                        "13",
                    ]
                ),
                badge_stats.EXIT_STALE,
            )


    def test_staleness_guard_candidate_descendant_allows_clock_skew(self) -> None:
        existing = {
            "commit_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "commit_timestamp": 1700000900,
            "run_number": 50,
        }
        stale, reason = badge_stats.is_stale_publish(
            existing,
            commit_timestamp=1700000100,
            commit_sha="bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            run_number=10,
            candidate_is_descendant=True,
        )
        self.assertFalse(stale)
        self.assertIn("descendant", reason)

    def test_cmd_generate_validation_failures(self) -> None:
        valid_rust = {"passed": 100, "failed": 0, "ignored": 1, "suites": 3}
        valid_ctest = {"passed": 10, "failed": 0, "skipped": 1, "total": 11}
        valid_repo = {
            "dbus": {"methods": 10, "signals": 2},
            "spdx": {"covered": 5, "total": 5},
        }

        def run_generate(
            rust_payload: object,
            ctest_payload: object,
            repo_payload: object,
        ) -> int:
            with tempfile.TemporaryDirectory() as tmp:
                tmp_dir = Path(tmp)
                rust_path = tmp_dir / "rust.json"
                ctest_path = tmp_dir / "ctest.json"
                repo_path = tmp_dir / "repo.json"
                out_dir = tmp_dir / "out"

                for path, payload in (
                    (rust_path, rust_payload),
                    (ctest_path, ctest_payload),
                    (repo_path, repo_payload),
                ):
                    if isinstance(payload, str):
                        path.write_text(payload, encoding="utf-8")
                    else:
                        path.write_text(json.dumps(payload), encoding="utf-8")

                return badge_stats.main(
                    [
                        "generate",
                        "--rust-stats",
                        str(rust_path),
                        "--ctest-stats",
                        str(ctest_path),
                        "--repo-stats",
                        str(repo_path),
                        "--out-dir",
                        str(out_dir),
                        "--commit-sha",
                        "1111111111111111111111111111111111111111",
                        "--commit-timestamp",
                        "1700000500",
                        "--run-id",
                        "1",
                        "--run-number",
                        "1",
                    ]
                )

        # Booleans in JSON
        self.assertEqual(
            run_generate({**valid_rust, "passed": True}, valid_ctest, valid_repo),
            1,
        )
        self.assertEqual(
            run_generate(valid_rust, {**valid_ctest, "failed": False}, valid_repo),
            1,
        )
        # Negative numbers
        self.assertEqual(
            run_generate({**valid_rust, "ignored": -1}, valid_ctest, valid_repo),
            1,
        )
        self.assertEqual(
            run_generate(valid_rust, {**valid_ctest, "skipped": -1}, valid_repo),
            1,
        )
        # ctest.total != passed + failed + skipped
        self.assertEqual(
            run_generate(valid_rust, {**valid_ctest, "total": 99}, valid_repo),
            1,
        )
        # rust.failed > 0
        self.assertEqual(
            run_generate({**valid_rust, "failed": 1}, valid_ctest, valid_repo),
            1,
        )
        # Invalid JSON and non-object JSON
        self.assertEqual(
            run_generate("{not-valid-json", valid_ctest, valid_repo),
            1,
        )
        self.assertEqual(
            run_generate(valid_rust, valid_ctest, ["not", "a", "dict"]),
            1,
        )
        # Invalid rust.suites <= 0 and rust.passed <= 0
        self.assertEqual(
            run_generate({**valid_rust, "suites": 0}, valid_ctest, valid_repo),
            1,
        )
        self.assertEqual(
            run_generate({**valid_rust, "passed": 0}, valid_ctest, valid_repo),
            1,
        )
        # Invalid dbus (methods <= 0, signals <= 0, non-dict)
        self.assertEqual(
            run_generate(
                valid_rust,
                valid_ctest,
                {**valid_repo, "dbus": {"methods": 0, "signals": 2}},
            ),
            1,
        )
        self.assertEqual(
            run_generate(
                valid_rust,
                valid_ctest,
                {**valid_repo, "dbus": {"methods": 10, "signals": 0}},
            ),
            1,
        )
        self.assertEqual(
            run_generate(valid_rust, valid_ctest, {**valid_repo, "dbus": "not-a-dict"}),
            1,
        )
        # Invalid spdx (total <= 0, covered > total, non-dict)
        self.assertEqual(
            run_generate(
                valid_rust,
                valid_ctest,
                {**valid_repo, "spdx": {"covered": 0, "total": 0}},
            ),
            1,
        )
        self.assertEqual(
            run_generate(
                valid_rust,
                valid_ctest,
                {**valid_repo, "spdx": {"covered": 6, "total": 5}},
            ),
            1,
        )
        self.assertEqual(
            run_generate(valid_rust, valid_ctest, {**valid_repo, "spdx": ["not", "a", "dict"]}),
            1,
        )
        # Directory passed to --existing-meta in check-freshness
        with tempfile.TemporaryDirectory() as tmp:
            meta_dir = Path(tmp) / "meta_dir"
            meta_dir.mkdir()
            self.assertEqual(
                badge_stats.main(
                    [
                        "check-freshness",
                        "--existing-meta",
                        str(meta_dir),
                        "--commit-sha",
                        "1111111111111111111111111111111111111111",
                        "--commit-timestamp",
                        "1700000500",
                        "--run-number",
                        "1",
                    ]
                ),
                1,
            )

    def test_cli_allow_flags(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)

            # parse-rust --allow-failures
            rust_log = tmp_dir / "cargo.log"
            rust_out = tmp_dir / "rust.json"
            rust_log.write_text(
                "test result: FAILED. 3 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n",
                encoding="utf-8",
            )
            self.assertEqual(
                badge_stats.main(["parse-rust", "--log", str(rust_log)]),
                1,
            )
            self.assertEqual(
                badge_stats.main(
                    ["parse-rust", "--log", str(rust_log), "--out", str(rust_out), "--allow-failures"]
                ),
                0,
            )
            rust_data = json.loads(rust_out.read_text(encoding="utf-8"))
            self.assertEqual(rust_data["passed"], 3)
            self.assertEqual(rust_data["failed"], 1)

            # parse-ctest --allow-failures
            junit_xml = tmp_dir / "ctest.xml"
            ctest_out = tmp_dir / "ctest.json"
            junit_xml.write_text(
                '<testsuite tests="2" failures="1" errors="0" skipped="0">'
                '<testcase name="t1"/><testcase name="t2"><failure message="boom"/></testcase>'
                "</testsuite>\n",
                encoding="utf-8",
            )
            self.assertEqual(
                badge_stats.main(["parse-ctest", "--junit", str(junit_xml)]),
                1,
            )
            self.assertEqual(
                badge_stats.main(
                    ["parse-ctest", "--junit", str(junit_xml), "--out", str(ctest_out), "--allow-failures"]
                ),
                0,
            )
            ctest_data = json.loads(ctest_out.read_text(encoding="utf-8"))
            self.assertEqual(ctest_data["passed"], 1)
            self.assertEqual(ctest_data["failed"], 1)

            # scan-repo --allow-missing-spdx
            repo_dir = tmp_dir / "repo"
            iface = repo_dir / "crates/ucc-dbus/src/interface.rs"
            iface.parent.mkdir(parents=True)
            clean_env = {
                k: v for k, v in os.environ.items() if not k.startswith("GIT_")
            }
            clean_env.update(
                {
                    "GIT_CONFIG_GLOBAL": os.devnull,
                    "GIT_CONFIG_NOSYSTEM": "1",
                    "GIT_TERMINAL_PROMPT": "0",
                }
            )
            subprocess.run(
                ["git", "-C", str(repo_dir), "init", "-q"],
                check=True,
                env=clean_env,
            )
            iface.write_text(
                "// SPDX-License-Identifier: GPL-3.0-or-later\n"
                "#[zbus(signal)]\n"
                "async fn sig();\n"
                '#[zbus(name = "Ping")]\n'
                "async fn ping(&self) {}\n",
                encoding="utf-8",
            )
            missing_spdx = repo_dir / "crates/ucc-dbus/src/no_header.rs"
            missing_spdx.write_text("pub fn helper() {}\n", encoding="utf-8")
            subprocess.run(
                ["git", "-C", str(repo_dir), "add", "."],
                check=True,
                env=clean_env,
            )
            repo_out = tmp_dir / "repo.json"

            self.assertEqual(
                badge_stats.main(["scan-repo", "--repo-root", str(repo_dir)]),
                1,
            )
            self.assertEqual(
                badge_stats.main(
                    [
                        "scan-repo",
                        "--repo-root",
                        str(repo_dir),
                        "--out",
                        str(repo_out),
                        "--allow-missing-spdx",
                    ]
                ),
                0,
            )
            repo_data = json.loads(repo_out.read_text(encoding="utf-8"))
            self.assertEqual(repo_data["dbus"], {"methods": 1, "signals": 1})
            self.assertEqual(repo_data["spdx"]["covered"], 1)
            self.assertEqual(repo_data["spdx"]["total"], 2)
            self.assertEqual(repo_data["spdx"]["missing_count"], 1)

    def test_coerce_meta_int_rejects_float(self) -> None:
        for bad_value in (1.5, 1.0, float("inf"), float("nan")):
            with self.subTest(value=bad_value):
                with self.assertRaisesRegex(ValueError, "float is not a valid integer"):
                    badge_stats._coerce_meta_int(bad_value, "commit_timestamp")

        for bad_value, expected_type in (
            (None, "NoneType"),
            (True, "bool"),
            (False, "bool"),
            ("123", "str"),
            ("not-an-int", "str"),
        ):
            with self.subTest(value=bad_value):
                with self.assertRaisesRegex(
                    ValueError, f"{expected_type} is not a valid integer"
                ):
                    badge_stats._coerce_meta_int(bad_value, "commit_timestamp")

        with self.assertRaisesRegex(ValueError, "expected >= 0"):
            badge_stats._coerce_meta_int(-1, "run_number", min_value=0)
        with self.assertRaisesRegex(ValueError, "expected >= 1"):
            badge_stats._coerce_meta_int(0, "commit_timestamp", min_value=1)
        with self.assertRaisesRegex(ValueError, "expected >= 1"):
            badge_stats._coerce_meta_int(-5, "commit_timestamp", min_value=1)

        self.assertEqual(badge_stats._coerce_meta_int(0, "run_number", min_value=0), 0)
        self.assertEqual(badge_stats._coerce_meta_int(1, "commit_timestamp", min_value=1), 1)

    def test_malformed_existing_meta_types(self) -> None:
        # None means no existing metadata file (first run) -> fresh
        stale_none, reason_none = badge_stats.is_stale_publish(
            None,
            commit_timestamp=1700000200,
            commit_sha="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            run_number=1,
        )
        self.assertFalse(stale_none)
        self.assertEqual(reason_none, "no existing badge metadata")

        # Valid boundary existing_meta (7-char mixed-case hex, timestamp=1, run_number=0)
        stale_boundary, _ = badge_stats.is_stale_publish(
            {"commit_sha": "AbCdEf1", "commit_timestamp": 1, "run_number": 0},
            commit_timestamp=2,
            commit_sha="bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            run_number=0,
        )
        self.assertFalse(stale_boundary)

        with self.assertRaises(ValueError):
            badge_stats.is_stale_publish(
                "not-a-dict",  # type: ignore[arg-type]
                commit_timestamp=1700000200,
                commit_sha="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                run_number=1,
            )

        valid_sha = "aaaaaaa"
        bad_cases: list[tuple[str, dict[str, object], str]] = [
            ("empty-dict", {}, "non-empty JSON object"),
            (
                "missing-commit-sha",
                {"commit_timestamp": 1700000200, "run_number": 1},
                "commit_sha",
            ),
            (
                "missing-commit-timestamp",
                {"commit_sha": valid_sha, "run_number": 1},
                "commit_timestamp",
            ),
            (
                "missing-run-number",
                {"commit_sha": valid_sha, "commit_timestamp": 1700000200},
                "run_number",
            ),
            (
                "none-commit-sha",
                {"commit_sha": None, "commit_timestamp": 1700000200, "run_number": 1},
                "commit_sha",
            ),
            (
                "none-commit-timestamp",
                {"commit_sha": valid_sha, "commit_timestamp": None, "run_number": 1},
                "commit_timestamp",
            ),
            (
                "none-run-number",
                {"commit_sha": valid_sha, "commit_timestamp": 1700000200, "run_number": None},
                "run_number",
            ),
            (
                "int-commit-sha",
                {"commit_sha": 12345, "commit_timestamp": 1700000200, "run_number": 1},
                "commit_sha",
            ),
            (
                "empty-commit-sha",
                {"commit_sha": "", "commit_timestamp": 1700000200, "run_number": 1},
                "commit_sha",
            ),
            (
                "nonhex-commit-sha",
                {"commit_sha": "not-a-hex-sha", "commit_timestamp": 1700000200, "run_number": 1},
                "commit_sha",
            ),
            (
                "short-commit-sha",
                {"commit_sha": "123456", "commit_timestamp": 1700000200, "run_number": 1},
                "commit_sha",
            ),
            (
                "long-commit-sha",
                {"commit_sha": "a" * 41, "commit_timestamp": 1700000200, "run_number": 1},
                "commit_sha",
            ),
            (
                "newline-commit-sha",
                {"commit_sha": "abcdef1\n", "commit_timestamp": 1700000200, "run_number": 1},
                "commit_sha",
            ),
            (
                "bool-commit-timestamp",
                {"commit_sha": valid_sha, "commit_timestamp": True, "run_number": 1},
                "commit_timestamp",
            ),
            (
                "str-commit-timestamp",
                {"commit_sha": valid_sha, "commit_timestamp": "not-an-int", "run_number": 1},
                "commit_timestamp",
            ),
            (
                "numeric-str-commit-timestamp",
                {"commit_sha": valid_sha, "commit_timestamp": "1700000200", "run_number": 1},
                "commit_timestamp",
            ),
            (
                "zero-commit-timestamp",
                {"commit_sha": valid_sha, "commit_timestamp": 0, "run_number": 1},
                "commit_timestamp",
            ),
            (
                "negative-commit-timestamp",
                {"commit_sha": valid_sha, "commit_timestamp": -10, "run_number": 1},
                "commit_timestamp",
            ),
            (
                "float-commit-timestamp",
                {"commit_sha": valid_sha, "commit_timestamp": 1700000200.5, "run_number": 1},
                "commit_timestamp",
            ),
            (
                "bool-run-number",
                {"commit_sha": valid_sha, "commit_timestamp": 1700000200, "run_number": False},
                "run_number",
            ),
            (
                "str-run-number",
                {"commit_sha": valid_sha, "commit_timestamp": 1700000200, "run_number": "1"},
                "run_number",
            ),
            (
                "negative-run-number",
                {"commit_sha": valid_sha, "commit_timestamp": 1700000200, "run_number": -1},
                "run_number",
            ),
            (
                "float-run-number",
                {"commit_sha": valid_sha, "commit_timestamp": 1700000200, "run_number": 1.0},
                "run_number",
            ),
        ]
        for label, bad_meta, expected_msg in bad_cases:
            with self.subTest(case=label):
                with self.assertRaisesRegex(ValueError, expected_msg):
                    badge_stats.is_stale_publish(
                        bad_meta,
                        commit_timestamp=1700000200,
                        commit_sha="bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                        run_number=2,
                    )

        with tempfile.TemporaryDirectory() as tmp:
            meta_path = Path(tmp) / "meta.json"
            cli_bad_raws = [
                "{bad-json",
                "[]",
                "{}",
                '{"commit_sha": 123}',
                json.dumps({"commit_sha": valid_sha, "run_number": 1}),
                json.dumps({"commit_sha": valid_sha, "commit_timestamp": 1700000200}),
                json.dumps({"commit_sha": valid_sha, "commit_timestamp": -1, "run_number": 1}),
                json.dumps({"commit_sha": valid_sha, "commit_timestamp": 1700000200, "run_number": -1}),
                json.dumps({"commit_sha": "zzzzzzzzzz", "commit_timestamp": 1700000200, "run_number": 1}),
            ]
            for raw in cli_bad_raws:
                with self.subTest(raw=raw):
                    meta_path.write_text(raw, encoding="utf-8")
                    stderr_buf = io.StringIO()
                    with contextlib.redirect_stderr(stderr_buf):
                        rc = badge_stats.main(
                            [
                                "check-freshness",
                                "--existing-meta",
                                str(meta_path),
                                "--commit-sha",
                                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                                "--commit-timestamp",
                                "1700000200",
                                "--run-number",
                                "2",
                            ]
                        )
                    self.assertEqual(rc, 1)
                    self.assertIn("error:", stderr_buf.getvalue())

            # Fail-closed with --repo-root as well (e.g. {} or non-hex commit_sha must not skip merge-base)
            if (REPO_ROOT / ".git").exists():
                for raw in (
                    "{}",
                    json.dumps(
                        {
                            "commit_sha": "not-a-hex-sha",
                            "commit_timestamp": 1700000200,
                            "run_number": 1,
                        }
                    ),
                ):
                    with self.subTest(repo_root_raw=raw):
                        meta_path.write_text(raw, encoding="utf-8")
                        stderr_buf = io.StringIO()
                        with contextlib.redirect_stderr(stderr_buf):
                            rc = badge_stats.main(
                                [
                                    "check-freshness",
                                    "--existing-meta",
                                    str(meta_path),
                                    "--repo-root",
                                    str(REPO_ROOT),
                                    "--commit-sha",
                                    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                                    "--commit-timestamp",
                                    "1700000200",
                                    "--run-number",
                                    "2",
                                ]
                            )
                        self.assertEqual(rc, 1)
                        self.assertIn("error:", stderr_buf.getvalue())


    def test_check_freshness_shallow_clone_warns_and_falls_back(self) -> None:
        clean_env = {
            k: v for k, v in os.environ.items() if not k.startswith("GIT_")
        }
        clean_env.update(
            {
                "GIT_CONFIG_GLOBAL": os.devnull,
                "GIT_CONFIG_NOSYSTEM": "1",
                "GIT_TERMINAL_PROMPT": "0",
            }
        )
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            origin_repo = tmp_dir / "origin"
            origin_repo.mkdir()
            subprocess.run(
                ["git", "-C", str(origin_repo), "init", "-q"],
                check=True,
                env=clean_env,
            )
            subprocess.run(
                ["git", "-C", str(origin_repo), "config", "user.name", "UCC Test"],
                check=True,
                env=clean_env,
            )
            subprocess.run(
                [
                    "git",
                    "-C",
                    str(origin_repo),
                    "config",
                    "user.email",
                    "ucc-test@example.invalid",
                ],
                check=True,
                env=clean_env,
            )
            (origin_repo / "file.txt").write_text("v1\n", encoding="utf-8")
            subprocess.run(
                ["git", "-C", str(origin_repo), "add", "file.txt"],
                check=True,
                env=clean_env,
            )
            subprocess.run(
                [
                    "git",
                    "-C",
                    str(origin_repo),
                    "commit",
                    "-q",
                    "--no-gpg-sign",
                    "-m",
                    "parent",
                ],
                check=True,
                env=clean_env,
            )
            parent_sha = subprocess.check_output(
                ["git", "-C", str(origin_repo), "rev-parse", "HEAD"],
                text=True,
                env=clean_env,
            ).strip()

            (origin_repo / "file.txt").write_text("v2\n", encoding="utf-8")
            subprocess.run(
                ["git", "-C", str(origin_repo), "add", "file.txt"],
                check=True,
                env=clean_env,
            )
            subprocess.run(
                [
                    "git",
                    "-C",
                    str(origin_repo),
                    "commit",
                    "-q",
                    "--no-gpg-sign",
                    "-m",
                    "head",
                ],
                check=True,
                env=clean_env,
            )
            head_sha = subprocess.check_output(
                ["git", "-C", str(origin_repo), "rev-parse", "HEAD"],
                text=True,
                env=clean_env,
            ).strip()

            shallow_repo = tmp_dir / "shallow"
            subprocess.run(
                [
                    "git",
                    "clone",
                    "-q",
                    "--no-local",
                    "--depth=1",
                    str(origin_repo),
                    str(shallow_repo),
                ],
                check=True,
                env=clean_env,
            )
            is_shallow = subprocess.check_output(
                ["git", "-C", str(shallow_repo), "rev-parse", "--is-shallow-repository"],
                text=True,
                env=clean_env,
            ).strip()
            self.assertEqual(is_shallow, "true")

            meta_path = tmp_dir / "meta.json"
            meta_path.write_text(
                json.dumps(
                    {
                        "commit_sha": parent_sha,
                        "commit_timestamp": 1700000100,
                        "run_number": 10,
                    }
                )
                + "\n",
                encoding="utf-8",
            )

            stderr_buf = io.StringIO()
            with contextlib.redirect_stderr(stderr_buf):
                rc = badge_stats.main(
                    [
                        "check-freshness",
                        "--existing-meta",
                        str(meta_path),
                        "--repo-root",
                        str(shallow_repo),
                        "--commit-sha",
                        head_sha,
                        "--commit-timestamp",
                        "1700000200",
                        "--run-number",
                        "11",
                    ]
                )
            self.assertEqual(rc, 0)
            stderr_text = stderr_buf.getvalue()
            self.assertIn("shallow", stderr_text.lower())
            self.assertIn("merge-base", stderr_text)
            self.assertIn("128", stderr_text)

            stale_stderr_buf = io.StringIO()
            with contextlib.redirect_stderr(stale_stderr_buf):
                stale_rc = badge_stats.main(
                    [
                        "check-freshness",
                        "--existing-meta",
                        str(meta_path),
                        "--repo-root",
                        str(shallow_repo),
                        "--commit-sha",
                        head_sha,
                        "--commit-timestamp",
                        "1700000050",
                        "--run-number",
                        "11",
                    ]
                )
            self.assertEqual(stale_rc, badge_stats.EXIT_STALE)
            stale_stderr_text = stale_stderr_buf.getvalue()
            self.assertIn("shallow", stale_stderr_text.lower())
            self.assertIn("merge-base", stale_stderr_text)
            self.assertIn("128", stale_stderr_text)

            # Invalid non-git --repo-root should exit 1 cleanly.
            not_a_repo = tmp_dir / "not_a_repo"
            not_a_repo.mkdir()
            err_buf = io.StringIO()
            with contextlib.redirect_stderr(err_buf):
                bad_rc = badge_stats.main(
                    [
                        "check-freshness",
                        "--existing-meta",
                        str(meta_path),
                        "--repo-root",
                        str(not_a_repo),
                        "--commit-sha",
                        head_sha,
                        "--commit-timestamp",
                        "1700000200",
                        "--run-number",
                        "11",
                    ]
                )
            self.assertEqual(bad_rc, 1)
            self.assertIn("error:", err_buf.getvalue())

    def test_write_json_cleans_up_tmp_file_on_replace_oserror(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            target = tmp_dir / "badge.json"
            with mock.patch.object(
                badge_stats.os,
                "replace",
                side_effect=OSError("simulated replace failure"),
            ):
                with self.assertRaises(OSError):
                    badge_stats._write_json(target, {"schemaVersion": 1})
            self.assertFalse(target.exists())
            self.assertEqual(list(tmp_dir.glob(".*.tmp")), [])

    def test_cli_exits_cleanly_on_missing_input_files(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            missing = tmp_dir / "does-not-exist"
            cases = [
                ["parse-rust", "--log", str(missing / "rust.log")],
                ["parse-ctest", "--junit", str(missing / "ctest.xml")],
                ["scan-repo", "--repo-root", str(missing)],
                [
                    "generate",
                    "--rust-stats",
                    str(missing / "rust.json"),
                    "--ctest-stats",
                    str(missing / "ctest.json"),
                    "--repo-stats",
                    str(missing / "repo.json"),
                    "--out-dir",
                    str(tmp_dir / "out"),
                    "--commit-sha",
                    "1111111111111111111111111111111111111111",
                    "--commit-timestamp",
                    "1700000500",
                    "--run-id",
                    "1",
                    "--run-number",
                    "1",
                ],
            ]
            for argv in cases:
                with self.subTest(argv=argv):
                    stderr_buf = io.StringIO()
                    with contextlib.redirect_stderr(stderr_buf):
                        rc = badge_stats.main(argv)
                    self.assertEqual(rc, 1)
                    self.assertIn("error:", stderr_buf.getvalue())

    def test_cmd_generate_rejects_invalid_metadata_args(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            rust_path = tmp_dir / "rust.json"
            ctest_path = tmp_dir / "ctest.json"
            repo_path = tmp_dir / "repo.json"
            rust_path.write_text(
                json.dumps({"passed": 100, "failed": 0, "ignored": 0, "suites": 2}),
                encoding="utf-8",
            )
            ctest_path.write_text(
                json.dumps({"passed": 10, "failed": 0, "skipped": 0, "total": 10}),
                encoding="utf-8",
            )
            repo_path.write_text(
                json.dumps(
                    {
                        "dbus": {"methods": 10, "signals": 2},
                        "spdx": {"covered": 5, "total": 5},
                    }
                ),
                encoding="utf-8",
            )

            invalid_cases = [
                ("bad-sha-nonhex", "zzzzzzzzzz", "1700000500", "1"),
                ("bad-sha-short", "123456", "1700000500", "1"),
                ("bad-sha-long", "a" * 41, "1700000500", "1"),
                ("bad-ts-zero", "abcdef1", "0", "1"),
                ("bad-ts-negative", "abcdef1", "-5", "1"),
                ("bad-run-negative", "abcdef1", "1700000500", "-1"),
            ]
            for label, sha, ts, run_num in invalid_cases:
                with self.subTest(case=label):
                    out_dir = tmp_dir / f"out-{label}"
                    stderr_buf = io.StringIO()
                    with contextlib.redirect_stderr(stderr_buf):
                        rc = badge_stats.main(
                            [
                                "generate",
                                "--rust-stats",
                                str(rust_path),
                                "--ctest-stats",
                                str(ctest_path),
                                "--repo-stats",
                                str(repo_path),
                                "--out-dir",
                                str(out_dir),
                                "--commit-sha",
                                sha,
                                "--commit-timestamp",
                                ts,
                                "--run-id",
                                "42",
                                "--run-number",
                                run_num,
                            ]
                        )
                    self.assertEqual(rc, 1)
                    self.assertIn("error:", stderr_buf.getvalue())
                    self.assertFalse(out_dir.exists())

            # Boundary valid values (7-char hex SHA, timestamp=1, run_number=0)
            ok_dir = tmp_dir / "out-valid"
            rc = badge_stats.main(
                [
                    "generate",
                    "--rust-stats",
                    str(rust_path),
                    "--ctest-stats",
                    str(ctest_path),
                    "--repo-stats",
                    str(repo_path),
                    "--out-dir",
                    str(ok_dir),
                    "--commit-sha",
                    "AbCdEf1",
                    "--commit-timestamp",
                    "1",
                    "--run-id",
                    "42",
                    "--run-number",
                    "0",
                ]
            )
            self.assertEqual(rc, 0)
            self.assertTrue((ok_dir / "meta.json").is_file())

    def test_cmd_check_freshness_rejects_invalid_metadata_args(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            missing_meta = tmp_dir / "does-not-exist.json"
            invalid_cases = [
                ("bad-sha-nonhex", "zzzzzzzzzz", "1700000500", "1"),
                ("bad-sha-short", "123456", "1700000500", "1"),
                ("bad-sha-long", "a" * 41, "1700000500", "1"),
                ("bad-ts-zero", "abcdef1", "0", "1"),
                ("bad-ts-negative", "abcdef1", "-5", "1"),
                ("bad-run-negative", "abcdef1", "1700000500", "-1"),
            ]
            for label, sha, ts, run_num in invalid_cases:
                with self.subTest(case=label):
                    stderr_buf = io.StringIO()
                    with contextlib.redirect_stderr(stderr_buf):
                        rc = badge_stats.main(
                            [
                                "check-freshness",
                                "--existing-meta",
                                str(missing_meta),
                                "--commit-sha",
                                sha,
                                "--commit-timestamp",
                                ts,
                                "--run-number",
                                run_num,
                            ]
                        )
                    self.assertEqual(rc, 1)
                    self.assertIn("error:", stderr_buf.getvalue())

            # Boundary valid values (7-char hex SHA, timestamp=1, run_number=0)
            rc = badge_stats.main(
                [
                    "check-freshness",
                    "--existing-meta",
                    str(missing_meta),
                    "--commit-sha",
                    "AbCdEf1",
                    "--commit-timestamp",
                    "1",
                    "--run-number",
                    "0",
                ]
            )
            self.assertEqual(rc, 0)

    def test_cmd_check_freshness_rejects_dangling_symlink_existing_meta(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            dangling_meta = tmp_dir / "dangling-meta.json"
            try:
                os.symlink(tmp_dir / "missing-target.json", dangling_meta)
            except (OSError, NotImplementedError) as exc:
                self.skipTest(f"symlinks unavailable on this platform: {exc}")
            self.assertTrue(dangling_meta.is_symlink())
            self.assertFalse(dangling_meta.exists())

            stderr_buf = io.StringIO()
            with contextlib.redirect_stderr(stderr_buf):
                rc = badge_stats.main(
                    [
                        "check-freshness",
                        "--existing-meta",
                        str(dangling_meta),
                        "--commit-sha",
                        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                        "--commit-timestamp",
                        "1700000500",
                        "--run-number",
                        "1",
                    ]
                )
            self.assertEqual(rc, 1)
            self.assertIn("error:", stderr_buf.getvalue())
            self.assertIn("expected regular file", stderr_buf.getvalue())


    def test_spdx_header_regex_rejects_empty_comment_closing_token(self) -> None:
        self.assertIsNone(
            badge_stats.SPDX_HEADER_RE.search("/* SPDX-License-Identifier: */")
        )
        self.assertIsNone(
            badge_stats.SPDX_HEADER_RE.search("/* SPDX-License-Identifier: () */")
        )
        self.assertIsNone(
            badge_stats.SPDX_HEADER_RE.search("# SPDX-License-Identifier:   ")
        )
        self.assertIsNotNone(
            badge_stats.SPDX_HEADER_RE.search(
                "// SPDX-License-Identifier: (GPL-3.0-or-later OR MIT)"
            )
        )
        self.assertIsNotNone(
            badge_stats.SPDX_HEADER_RE.search("// SPDX-License-Identifier: GPL-3.0-or-later")
        )
        self.assertIsNotNone(
            badge_stats.SPDX_HEADER_RE.search(
                "/* SPDX-License-Identifier: GPL-2.0-only WITH Linux-syscall-note */"
            )
        )

    def test_resolve_commit_sha_timeout_reports_timeout_not_missing_git(self) -> None:
        with unittest.mock.patch(
            "badge_stats.subprocess.run",
            side_effect=subprocess.TimeoutExpired(cmd=["git"], timeout=30),
        ):
            with self.assertRaises(ValueError) as ctx:
                badge_stats._resolve_commit_sha("/tmp/fake-repo", "abcdef1")
        msg = str(ctx.exception)
        self.assertIn("timed out", msg)
        self.assertNotIn("git executable not found", msg)

    def test_resolve_commit_sha_passes_safe_directory(self) -> None:
        captured: list[list[str]] = []

        def fake_run(cmd: list[str], **_kwargs: object) -> subprocess.CompletedProcess[str]:
            captured.append(cmd)
            return subprocess.CompletedProcess(
                cmd, 0, stdout="a" * 40 + "\n", stderr=""
            )

        expected_dir = str(Path("/tmp/fake-repo").resolve())
        with unittest.mock.patch("badge_stats.subprocess.run", side_effect=fake_run):
            resolved = badge_stats._resolve_commit_sha(expected_dir, "aaaaaaa")
        self.assertEqual(resolved, "a" * 40)
        self.assertEqual(len(captured), 1)
        self.assertIn("-c", captured[0])
        self.assertIn(f"safe.directory={expected_dir}", captured[0])



    def test_load_json_dict_rejects_duplicate_keys_and_nonstandard_constants(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            dup_path = Path(tmp) / "dup.json"
            dup_path.write_text(
                '{"commit_sha": "abcdef1", "commit_timestamp": 1700000999, "commit_timestamp": 1, "run_number": 1}\n',
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ValueError, "Duplicate JSON key"):
                badge_stats._load_json_dict(dup_path, "existing_meta")

            nan_path = Path(tmp) / "nan.json"
            nan_path.write_text(
                '{"commit_sha": "abcdef1", "commit_timestamp": 1700000000, "run_number": 1, "extra": NaN}\n',
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ValueError, "Non-standard JSON constant"):
                badge_stats._load_json_dict(nan_path, "existing_meta")

    def test_cmd_generate_rejects_empty_or_whitespace_run_id(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rust_path = root / "rust.json"
            ctest_path = root / "ctest.json"
            repo_path = root / "repo.json"
            rust_path.write_text('{"passed": 1, "failed": 0, "ignored": 0, "suites": 1}\n', encoding="utf-8")
            ctest_path.write_text('{"passed": 1, "failed": 0, "skipped": 0, "total": 1}\n', encoding="utf-8")
            repo_path.write_text('{"dbus": {"methods": 1, "signals": 1}, "spdx": {"covered": 1, "total": 1}}\n', encoding="utf-8")
            for bad_run_id in ("", "   "):
                rc = badge_stats.main(
                    [
                        "generate",
                        "--rust-stats",
                        str(rust_path),
                        "--ctest-stats",
                        str(ctest_path),
                        "--repo-stats",
                        str(repo_path),
                        "--out-dir",
                        str(root / "out"),
                        "--commit-sha",
                        "abcdef1",
                        "--commit-timestamp",
                        "1700000000",
                        "--run-id",
                        bad_run_id,
                        "--run-number",
                        "1",
                    ]
                )
                self.assertEqual(rc, 1)


    def test_r3_round24_dbus_stacked_attrs_and_raw_string_names(self) -> None:
        src = """
        #[zbus(signal)]
        #[zbus(name = "ProfileChanged")]
        async fn profile_changed() {}

        #[zbus(property)]
        #[zbus(name = "FanSpeed")]
        async fn fan_speed(&self) -> u32 { 0 }

        #[zbus(name = r"GetFoo")]
        async fn get_foo(&self) {}

        #[zbus(name = r#"GetBar"#)]
        async fn get_bar(&self) {}
        """
        stats = badge_stats.parse_dbus_interface(src)
        self.assertEqual(stats, badge_stats.DbusApiStats(methods=2, signals=1))

    @unittest.skipIf(os.name == "nt", "POSIX symlink test")
    def test_r3_round24_check_freshness_rejects_live_symlink_and_oversized_file(self) -> None:
        import argparse

        with tempfile.TemporaryDirectory() as tmp:
            td = Path(tmp)
            real = td / "real.json"
            real.write_text(
                json.dumps(
                    {
                        "commit_sha": "a" * 40,
                        "commit_timestamp": 1700000000,
                        "run_number": 1,
                    }
                ),
                encoding="utf-8",
            )
            link = td / "meta_link.json"
            link.symlink_to(real)
            args = argparse.Namespace(
                existing_meta=str(link),
                commit_sha="b" * 40,
                commit_timestamp=1700000100,
                run_number=2,
                repo_root=None,
                github_output=None,
            )
            with self.assertRaisesRegex(ValueError, "expected regular file"):
                badge_stats.cmd_check_freshness(args)

            big = td / "big.json"
            with big.open("wb") as fh:
                fh.truncate(badge_stats.MAX_TEXT_READ_BYTES + 1)
            with self.assertRaisesRegex(ValueError, "safety bound"):
                badge_stats._load_json_dict(big, "big_meta")




    def test_scan_spdx_coverage_fails_closed_on_eacces(self) -> None:
        import errno
        from unittest import mock

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "crates" / "ucc-dbus" / "src" / "a.rs"
            src.parent.mkdir(parents=True)
            src.write_text("// SPDX-License-Identifier: GPL-3.0-or-later\n", encoding="utf-8")
            with mock.patch("subprocess.check_output", return_value="crates/ucc-dbus/src/a.rs\0"):
                with mock.patch("os.open", side_effect=PermissionError(errno.EACCES, "Permission denied")):
                    with self.assertRaisesRegex(ValueError, "Failed to read tracked file"):
                        badge_stats.scan_spdx_coverage(root, require_full=True)


    def test_round30_read_regular_directory_and_symlinked_out_dir_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            td = Path(tmp)
            subdir = td / "adir"
            subdir.mkdir()
            with self.assertRaisesRegex(ValueError, "expected regular file"):
                badge_stats._read_regular_text_bounded(subdir, label="dir_test")

            if os.name != "nt":
                real_out = td / "real_out"
                real_out.mkdir()
                link_out = td / "link_out"
                link_out.symlink_to(real_out)
                with self.assertRaises(OSError):
                    badge_stats._write_json(link_out / "tests.json", {"ok": 1}, base_dir=link_out)
                nested_out = link_out / "nested"
                with self.assertRaises(OSError):
                    badge_stats._write_json(nested_out / "tests.json", {"ok": 1}, base_dir=nested_out)


    def test_cmd_generate_ui_stats_and_fail_closed(self) -> None:
        valid_rust = {"passed": 2281, "failed": 0, "ignored": 0, "suites": 12}
        valid_ui = {"passed": 78, "failed": 0, "ignored": 0, "suites": 2}
        valid_repo = {
            "dbus": {"methods": 158, "signals": 7},
            "spdx": {"covered": 725, "total": 725},
        }
        with tempfile.TemporaryDirectory() as tmp:
            td = Path(tmp)
            rust_path = td / "rust.json"
            ui_path = td / "ui.json"
            repo_path = td / "repo.json"
            out_dir = td / "out"
            rust_path.write_text(json.dumps(valid_rust), encoding="utf-8")
            ui_path.write_text(json.dumps(valid_ui), encoding="utf-8")
            repo_path.write_text(json.dumps(valid_repo), encoding="utf-8")
            rc = badge_stats.main(
                [
                    "generate",
                    "--rust-stats",
                    str(rust_path),
                    "--ui-stats",
                    str(ui_path),
                    "--repo-stats",
                    str(repo_path),
                    "--out-dir",
                    str(out_dir),
                    "--commit-sha",
                    "1111111111111111111111111111111111111111",
                    "--commit-timestamp",
                    "1700000500",
                    "--run-id",
                    "1",
                    "--run-number",
                    "1",
                ]
            )
            self.assertEqual(rc, 0)
            tests_badge = json.loads((out_dir / "tests.json").read_text(encoding="utf-8"))
            self.assertEqual(tests_badge["message"], "2281 Rust · 78 UI")
            self.assertEqual(tests_badge["color"], "brightgreen")
            meta = json.loads((out_dir / "meta.json").read_text(encoding="utf-8"))
            self.assertEqual(meta["ui"], valid_ui)
            self.assertNotIn("ctest", meta)

            ui_path.write_text(json.dumps({**valid_ui, "failed": 1}), encoding="utf-8")
            rc_fail = badge_stats.main(
                [
                    "generate",
                    "--rust-stats",
                    str(rust_path),
                    "--ui-stats",
                    str(ui_path),
                    "--repo-stats",
                    str(repo_path),
                    "--out-dir",
                    str(td / "out-fail"),
                    "--commit-sha",
                    "1111111111111111111111111111111111111111",
                    "--commit-timestamp",
                    "1700000500",
                    "--run-id",
                    "1",
                    "--run-number",
                    "1",
                ]
            )
            self.assertEqual(rc_fail, 1)


if __name__ == "__main__":
    unittest.main()
