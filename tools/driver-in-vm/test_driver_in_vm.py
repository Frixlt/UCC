#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Unit tests for causal VM restore verification (A3-RC-004)."""

from __future__ import annotations

import copy
import importlib.util
import errno
import os
import pathlib
import tempfile
import time
import unittest
import unittest.mock


def _load_runner():
    path = pathlib.Path(__file__).resolve().parent / "run_driver_in_vm.py"
    spec = importlib.util.spec_from_file_location("run_driver_in_vm", path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


RUNNER = _load_runner()


def _ev(tag: str, addr: str, val: str) -> dict[str, str]:
    return {"tag": tag, "addr": addr, "val": val}


def _baseline_events() -> list[dict[str, str]]:
    return [
        # Pre-deadman ioctl / ACPI baseline
        _ev("P", "0000", "0003"),
        _ev("Q", "0000", "00C3"),
        _ev("P", "0000", "0000"),
        _ev("Q", "0000", "00C0"),
        _ev("B", "0000", "0398"),
        _ev("D", "0000", "00C8"),
        _ev("M", "0000", "0002"),
        # Phase 1: deadman_c03_timeout (0x0751=0x40, duty=150=0x96 -> restore idx=11)
        _ev("W", "07C6", "0004"),
        _ev("W", "0751", "0040"),
        _ev("W", "1804", "0096"),
        _ev("W", "07C6", "0000"),
        _ev("W", "0751", "0000"),
        # Phase 2: deadman_sigkill_restore (clean RamFan 1.5: 0x0751=0xC0 without 0x1804 -> RMW BIT(6) restore -> 0x80)
        _ev("W", "07C6", "0004"),
        _ev("W", "0751", "00C0"),
        _ev("W", "07C6", "0000"),
        _ev("W", "0751", "0080"),
        # Phase 3: pm_suspend_resume_restore (0x0751=0x40 -> restore idx=20)
        _ev("W", "07C6", "0004"),
        _ev("W", "0751", "0040"),
        _ev("W", "07C6", "0000"),
        _ev("W", "0751", "0000"),
        # Phase 4: close auto-restore from Phase 3 re-claim
        _ev("W", "07C6", "0000"),
        _ev("W", "0751", "0000"),
        # Phase 5 (F-14): non-boost 0x0751=0x80 + TCC 0x0786=0x0A without deadman + teardown 0x0786=0x00
        _ev("W", "0751", "0080"),
        _ev("W", "0786", "000A"),
        _ev("W", "0786", "0000"),
        _ev("W", "0751", "0000"),
    ]


def _baseline_guest_report() -> dict:
    return {
        "all_passed": True,
        "tests": [
            {"name": "probe_and_info", "passed": True, "detail": "ok"},
            {"name": "hwmon_telemetry", "passed": True, "detail": "ok"},
            {"name": "ioctl_ec_smrw_pwup_wmi_gpu_mux", "passed": True, "detail": "ok"},
            {
                "name": "deadman_c03_timeout",
                "passed": True,
                "detail": "tok1=1 tok2=2 timeout_auto_restored=1",
            },
            {
                "name": "deadman_sigkill_restore",
                "passed": True,
                "detail": "tok3=3 sigkill_auto_restored=1",
            },
            {
                "name": "deadman_foreign_tgid_rejected",
                "passed": True,
                "detail": "tok=4 child_heartbeat=ESTALE child_manual_fan=EBUSY",
            },
            {
                "name": "pm_suspend_resume_restore",
                "passed": True,
                "detail": "tok4=5 tok5=6 s3_auto_restored=1",
            },
            {
                "name": "f14_non_boost_and_tcc_no_deadman",
                "passed": True,
                "detail": "non_boost_0751=0x80 tcc_0786=0x0a persisted_15s=1 teardown_0786_00=1",
            },
        ],
        "causal_windows": {
            "deadman_c03_timeout": {"start_event_idx": 10, "end_event_idx": 12},
            "deadman_sigkill_restore": {"start_event_idx": 15, "end_event_idx": 17},
            "pm_suspend_resume_restore": {"start_event_idx": 19, "end_event_idx": 21},
        },
    }


class CausalVmRestoreTests(unittest.TestCase):
    def test_positive_causal_vm_restore_passes(self) -> None:
        summary = RUNNER.verify_causal_vm_restore(
            _baseline_events(), guest_report=_baseline_guest_report()
        )
        self.assertEqual(summary["auto_fan_restore_pairs"], 4)
        self.assertEqual(summary["physical_progress_episodes"], 3)
        self.assertEqual(len(summary["causal_phase_witnesses"]), 3)
        self.assertEqual(summary["causal_phase_witnesses"][0]["c03_token"], 1)
        self.assertEqual(summary["causal_phase_witnesses"][1]["c03_token"], 3)
        self.assertEqual(summary["causal_phase_witnesses"][2]["c03_token"], 5)
        self.assertTrue(summary["f14_verified"])

    def test_rejects_clustered_pairs(self) -> None:
        events = [
            _ev("P", "0000", "0003"),
            _ev("Q", "0000", "00C3"),
            _ev("P", "0000", "0000"),
            _ev("Q", "0000", "00C0"),
            _ev("B", "0000", "0398"),
            _ev("D", "0000", "00C8"),
            _ev("M", "0000", "0002"),
            # All manual writes first, then 4 clustered restore pairs at the end
            _ev("W", "07C6", "0004"),
            _ev("W", "0751", "0040"),
            _ev("W", "1804", "0096"),
            _ev("W", "0751", "00C0"),
            _ev("W", "1804", "00A0"),
            _ev("W", "07C6", "0000"),
            _ev("W", "0751", "0000"),
            _ev("W", "07C6", "0000"),
            _ev("W", "0751", "0080"),
            _ev("W", "07C6", "0000"),
            _ev("W", "0751", "0000"),
            _ev("W", "07C6", "0000"),
            _ev("W", "0751", "0000"),
            _ev("W", "0751", "0080"),
            _ev("W", "0786", "000A"),
            _ev("W", "0786", "0000"),
            _ev("W", "0751", "0000"),
        ]
        with self.assertRaisesRegex(RuntimeError, "clustered|physical"):
            RUNNER.verify_causal_vm_restore(events, guest_report=_baseline_guest_report())

    def test_verify_causal_vm_restore_rejects_legacy_pwm_with_bit7_preserved(self) -> None:
        # Regression (Zone 8 P1): writing legacy PWM 0x1804 inside Phase 2 while keeping
        # restore_51=0x80 contradicts kernel uwcc_deadman.legacy_pwm_active (clears 0xC0 -> 0x00).
        events = copy.deepcopy(_baseline_events())
        p2_c0_idx = next(i for i, e in enumerate(events) if e == _ev("W", "0751", "00C0"))
        events.insert(p2_c0_idx + 1, _ev("W", "1804", "00A0"))
        with self.assertRaisesRegex(RuntimeError, "legacy_pwm_active"):
            RUNNER.verify_causal_vm_restore(events, guest_report=_baseline_guest_report())

    def test_rejects_duplicate_marker(self) -> None:
        report = copy.deepcopy(_baseline_guest_report())
        report["tests"].append(
            {
                "name": "deadman_c03_timeout",
                "passed": True,
                "detail": "tok1=1 tok2=2 timeout_auto_restored=1",
            }
        )
        with self.assertRaisesRegex(RuntimeError, "duplicate phase marker"):
            RUNNER.verify_causal_vm_restore(_baseline_events(), guest_report=report)

    def test_rejects_out_of_window(self) -> None:
        report = copy.deepcopy(_baseline_guest_report())
        report["causal_windows"]["deadman_sigkill_restore"] = {
            "start_event_idx": 1,
            "end_event_idx": 5,
        }
        with self.assertRaisesRegex(RuntimeError, "out-of-window"):
            RUNNER.verify_causal_vm_restore(_baseline_events(), guest_report=report)

    def test_rejects_wrong_order(self) -> None:
        # 1. Wrong phase order in guest_report
        report = copy.deepcopy(_baseline_guest_report())
        report["tests"][3], report["tests"][4] = report["tests"][4], report["tests"][3]
        with self.assertRaisesRegex(RuntimeError, "wrong restore phase order"):
            RUNNER.verify_causal_vm_restore(_baseline_events(), guest_report=report)

        # 2. Non-monotonic C03 token ordering
        report2 = copy.deepcopy(_baseline_guest_report())
        report2["tests"][4]["detail"] = "tok3=1 sigkill_auto_restored=1"
        with self.assertRaisesRegex(RuntimeError, "non-monotonic C03 token"):
            RUNNER.verify_causal_vm_restore(_baseline_events(), guest_report=report2)

    def test_rejects_no_physical_progress(self) -> None:
        # Insert a no-op restore pair before Phase 1 while EC is already in auto mode
        events = _baseline_events()
        events.insert(7, _ev("W", "07C6", "0000"))
        events.insert(8, _ev("W", "0751", "0000"))
        with self.assertRaisesRegex(RuntimeError, "lacked physical manual->auto progress"):
            RUNNER.verify_causal_vm_restore(events, guest_report=_baseline_guest_report())

    def test_f14_rejects_clobbered_0751_during_tcc_window(self) -> None:
        events = _baseline_events()
        tcc_idx = events.index(_ev("W", "0786", "000A"))
        events.insert(tcc_idx + 1, _ev("W", "0751", "0000"))
        with self.assertRaisesRegex(RuntimeError, "F-14 violation.*clobbered"):
            RUNNER.verify_causal_vm_restore(events, guest_report=_baseline_guest_report())

    def test_f14_rejects_missing_tcc_teardown(self) -> None:
        events = [e for e in _baseline_events() if e != _ev("W", "0786", "0000")]
        with self.assertRaisesRegex(RuntimeError, "0786.*0000"):
            RUNNER.verify_causal_vm_restore(events, guest_report=_baseline_guest_report())

    def test_f14_rejects_clobbered_non_boost_bit_on_sigkill_restore(self) -> None:
        events = _baseline_events()
        # Corrupt Phase 2 SIGKILL restore from 0x0080 (BIT(7) preserved) to 0x0000 (clobbered).
        sigkill_restore_idx = events.index(_ev("W", "0751", "0080"))
        events[sigkill_restore_idx] = _ev("W", "0751", "0000")
        with self.assertRaisesRegex(RuntimeError, "F-14 violation.*SIGKILL restore clobbered"):
            RUNNER.verify_causal_vm_restore(events, guest_report=_baseline_guest_report())


    def test_accepts_live_qemu_7_pair_shape_without_causal_windows(self) -> None:
        # Live QEMU shape includes idempotent close(fd1) after Phase 1 tok2,
        # idempotent close(fd) after deadman_foreign_tgid_rejected (tok=4),
        # and idempotent close(fd) after Phase 3 tok5 (tok=6), without causal_windows.
        events = _baseline_events()
        # Insert idempotent release-restore pair after Phase 1 (index 12)
        events.insert(12, _ev("W", "07C6", "0000"))
        events.insert(13, _ev("W", "0751", "0000"))
        # Insert idempotent release-restore pair after Phase 2 (from deadman_foreign_tgid_rejected close(fd))
        p2_end = events.index(_ev("W", "0751", "0080")) + 1
        events.insert(p2_end, _ev("W", "07C6", "0000"))
        events.insert(p2_end + 1, _ev("W", "0751", "0080"))
        # Insert idempotent release-restore pair after Phase 3 (immediately before F-14 tail)
        f14_idx = len(events) - 4
        events.insert(f14_idx, _ev("W", "07C6", "0000"))
        events.insert(f14_idx + 1, _ev("W", "0751", "0000"))
        report = copy.deepcopy(_baseline_guest_report())
        del report["causal_windows"]
        res = RUNNER.verify_causal_vm_restore(events, guest_report=report)
        self.assertEqual(res["auto_fan_restore_pairs"], 7)
        self.assertEqual(res["physical_progress_episodes"], 3)

    def test_rejects_stale_manual_entered_idx_after_non_adjacent_exit(self) -> None:
        events = _baseline_events()
        # Corrupt Phase 1 restore by inserting unrelated write between 07C6=0000 and 0751=0000,
        # then appending a no-op pair over already-auto state.
        p1_c6 = events.index(_ev("W", "07C6", "0000"))
        events.insert(p1_c6 + 1, _ev("W", "1804", "0096"))
        events.insert(p1_c6 + 3, _ev("W", "07C6", "0000"))
        events.insert(p1_c6 + 4, _ev("W", "0751", "0000"))
        with self.assertRaisesRegex(RuntimeError, "physical progress|lacked physical"):
            RUNNER.verify_causal_vm_restore(events, guest_report=_baseline_guest_report())

    def test_rejects_failed_phase_zero_token_and_bool_causal_windows(self) -> None:
        report_fail = copy.deepcopy(_baseline_guest_report())
        report_fail["tests"][3]["passed"] = False
        with self.assertRaisesRegex(RuntimeError, "failed in guest_report"):
            RUNNER.verify_causal_vm_restore(_baseline_events(), guest_report=report_fail)

        report_all_false = copy.deepcopy(_baseline_guest_report())
        report_all_false["all_passed"] = False
        with self.assertRaisesRegex(RuntimeError, "all_passed must be True"):
            RUNNER.verify_causal_vm_restore(_baseline_events(), guest_report=report_all_false)

        report_zero_tok = copy.deepcopy(_baseline_guest_report())
        report_zero_tok["tests"][3]["detail"] = "tok1=0 tok2=2 timeout_auto_restored=1"
        with self.assertRaisesRegex(RuntimeError, "non-monotonic C03 token"):
            RUNNER.verify_causal_vm_restore(_baseline_events(), guest_report=report_zero_tok)

        report_bool_win = copy.deepcopy(_baseline_guest_report())
        report_bool_win["causal_windows"]["deadman_c03_timeout"] = {
            "start_event_idx": False,
            "end_event_idx": 15,
        }
        with self.assertRaisesRegex(RuntimeError, "invalid causal window bounds"):
            RUNNER.verify_causal_vm_restore(_baseline_events(), guest_report=report_bool_win)

    def test_rejects_extra_manual_progress_episode(self) -> None:
        events = _baseline_events()
        # Append an unexpected 4th manual->auto episode before rmmod
        events.insert(-2, _ev("W", "07C6", "0004"))
        events.insert(-2, _ev("W", "0751", "0040"))
        events.insert(-2, _ev("W", "07C6", "0000"))
        events.insert(-2, _ev("W", "0751", "0000"))
        with self.assertRaisesRegex(RuntimeError, "unexpected manual->auto physical progress episode count"):
            RUNNER.verify_causal_vm_restore(events, guest_report=_baseline_guest_report())

    def test_parse_observer_log_extract_between_and_atomic_symlink_rejection(self) -> None:
        import tempfile
        with tempfile.TemporaryDirectory() as td:
            obs_path = pathlib.Path(td) / "obs.log"
            obs_lines = [f"UWCC_OBS:{e['tag']} {e['addr']} {e['val']}" for e in _baseline_events()]
            obs_path.write_text("\n".join(obs_lines) + "\n", encoding="utf-8")
            parsed = RUNNER.parse_and_verify_observer_log(obs_path, guest_report=_baseline_guest_report())
            self.assertEqual(parsed["physical_progress_episodes"], 3)
            obs_path.write_text("CORRUPT_LINE\n", encoding="utf-8")
            with self.assertRaises(RuntimeError):
                RUNNER.parse_and_verify_observer_log(obs_path)

            self.assertEqual(RUNNER.extract_between("A\nBEGIN\nhello\nEND\nB", "BEGIN", "END"), "hello")
            with self.assertRaises(RuntimeError):
                RUNNER.extract_between("no markers here", "BEGIN", "END")

            real_out = pathlib.Path(td) / "real.json"
            real_out.write_text("{}", encoding="utf-8")
            link_out = pathlib.Path(td) / "link.json"
            link_out.symlink_to(real_out)
            with self.assertRaises(RuntimeError):
                RUNNER._write_report_atomic(link_out, '{"ok": true}')
            good_out = pathlib.Path(td) / "good.json"
            RUNNER._write_report_atomic(good_out, '{"ok": true}')
            self.assertEqual(good_out.read_text(encoding="utf-8"), '{"ok": true}')
            RUNNER._write_report_atomic(good_out, '{"ok": false}')
            self.assertEqual(good_out.read_text(encoding="utf-8"), '{"ok": false}')



    def test_qmp_watcher_records_error_response(self) -> None:
        import socket
        import tempfile
        import threading
        from pathlib import Path

        with tempfile.TemporaryDirectory() as td:
            sock_path = Path(td) / "qmp.sock"
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as srv:
                srv.bind(str(sock_path))
                srv.listen(1)

                def serve() -> None:
                    conn, _ = srv.accept()
                    with conn:
                        conn.sendall(b'{"QMP":{"version":{}}}\n')
                        _ = conn.recv(4096)
                        conn.sendall(b'{"error":{"class":"GenericError","desc":"boom"}}\n')

                t = threading.Thread(target=serve, daemon=True)
                t.start()
                qmp_state: dict = {}
                lock = threading.Lock()
                stop_ev = threading.Event()
                try:
                    RUNNER.qmp_suspend_wakeup_watcher(sock_path, stop_ev, qmp_state, lock)
                finally:
                    t.join(timeout=2.0)
            self.assertIn("boom", str(qmp_state.get("error")))

    def test_check_dmesg_and_serial_tail_rejects_post_dmesg_panic(self) -> None:
        serial = (
            "===UWCC_DRIVER_VM_DMESG_BEGIN===\n"
            "uwcc_rs: dead-man switch restored automatic EC fan control\n"
            "===UWCC_DRIVER_VM_DMESG_END===\n"
            "Kernel panic - not syncing: poweroff fault\n"
        )
        with self.assertRaisesRegex(RuntimeError, "serial tail after"):
            RUNNER.check_dmesg_and_serial_tail(serial)

    def test_rejects_missing_manual_c6_bit2_after_stale_c6_zero_exit(self) -> None:
        events = _baseline_events()
        # Find the first manual 07C6=0004 entry and insert an auto-exit 07C6=0000 before 0751=0040
        # so the subsequent manual entry via 0751=0040 must NOT inherit stale 0x04 in manual_c6.
        c6_idx = next(i for i, e in enumerate(events) if e == _ev("W", "07C6", "0004"))
        events.insert(c6_idx + 1, _ev("W", "07C6", "0000"))
        with self.assertRaisesRegex(RuntimeError, "0x07C6"):
            RUNNER.verify_causal_vm_restore(events)

    def test_rejects_restore_pairs_out_of_bounds_and_causal_window_bounds(self) -> None:
        # Remove the final 4th (rmmod) restore pair so only 3 restore pairs remain (< 4).
        too_few = _baseline_events()
        last_c6 = max(i for i, e in enumerate(too_few) if e == _ev("W", "07C6", "0000"))
        del too_few[last_c6 : last_c6 + 2]
        with self.assertRaisesRegex(RuntimeError, r"expected 4\.\.=7 auto-fan restore pairs"):
            RUNNER.verify_causal_vm_restore(too_few)

        # Append 4 extra restore pairs so 8 restore pairs exist (> 7).
        too_many = _baseline_events()
        for _ in range(4):
            too_many.extend([_ev("W", "07C6", "0000"), _ev("W", "0751", "0000")])
        with self.assertRaisesRegex(RuntimeError, r"expected 4\.\.=7 auto-fan restore pairs"):
            RUNNER.verify_causal_vm_restore(too_many)

        base = _baseline_events()
        rep_oob = _baseline_guest_report()
        rep_oob["causal_windows"]["pm_suspend_resume_restore"]["end_event_idx"] = len(base)
        with self.assertRaisesRegex(RuntimeError, "invalid causal window bounds"):
            RUNNER.verify_causal_vm_restore(base, guest_report=rep_oob)

        rep_ov = _baseline_guest_report()
        rep_ov["causal_windows"]["deadman_c03_timeout"]["end_event_idx"] = 15
        with self.assertRaisesRegex(RuntimeError, "overlapping/non-monotonic causal window"):
            RUNNER.verify_causal_vm_restore(base, guest_report=rep_ov)

    def test_resolve_qemu_explicit_missing_fails_closed(self) -> None:
        with self.assertRaisesRegex(RuntimeError, "explicit --qemu"):
            RUNNER.resolve_qemu("/nonexistent/path/to/qemu-system-x86_64")

    def test_qmp_watcher_rejects_non_dict_json(self) -> None:
        import socket
        import tempfile
        import threading
        from pathlib import Path

        with tempfile.TemporaryDirectory() as td:
            sock_path = Path(td) / "qmp.sock"
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as srv:
                srv.bind(str(sock_path))
                srv.listen(1)

                def serve() -> None:
                    conn, _ = srv.accept()
                    with conn:
                        conn.sendall(b'{"QMP":{"version":{}}}\n')
                        _ = conn.recv(4096)
                        conn.sendall(b'null\n')

                t = threading.Thread(target=serve, daemon=True)
                t.start()
                qmp_state: dict = {}
                lock = threading.Lock()
                stop_ev = threading.Event()
                try:
                    RUNNER.qmp_suspend_wakeup_watcher(sock_path, stop_ev, qmp_state, lock)
                finally:
                    t.join(timeout=2.0)
            self.assertIn("non-object JSON", str(qmp_state.get("error")))

    def test_run_driver_in_vm_rejects_non_positive_timeout(self) -> None:
        import argparse

        args = argparse.Namespace(kver="6.12.0-arch1-1", timeout=0)
        with self.assertRaisesRegex(ValueError, "timeout must be an integer in 1..="):
            RUNNER.run_driver_in_vm(args)

    def test_ucc06_acpi_shim_dispatch_frontier_and_outcome_unknown(self) -> None:
        """UCC-06: verify EC write dispatch frontier after RMW read and before every ACPICA retry."""
        from pathlib import Path

        shim_path = Path(__file__).resolve().parents[2] / "kernel" / "uwcc-rs" / "src" / "acpi_shim.c"
        text = shim_path.read_text(encoding="utf-8")

        # 1. Static structural verification on acpi_shim.c
        write_start = text.index("static int uwcc_ec_write_locked(")
        write_end = text.index("static bool uwcc_hwmon_cache_try_get(", write_start)
        write_body = text[write_start:write_end]
        loop_pos = write_body.index("for (attempt = 0; attempt < UWCC_EC_MAX_RETRIES; attempt++)")
        frontier_pos = write_body.index("uwcc_ec_write_dispatch_frontier_locked(", loop_pos)
        eval_pos = write_body.index("acpi_evaluate_object(uwcc_ecrw_handle", loop_pos)
        self.assertLess(
            frontier_pos,
            eval_pos,
            "UCC-06: dispatch frontier must execute inside retry loop before acpi_evaluate_object",
        )
        self.assertIn("dispatched_any = true;", write_body[frontier_pos:eval_pos])
        self.assertIn("++uwcc_deadman.unknown_outcome_writes;", text)
        self.assertIn(".enforce = true,", text)
        self.assertIn("uwcc_ec_rmw_locked(NULL, 0x07C6U, 0x07U, 0x07U, 0x00U);", text)

        # 2. Controlled barrier simulation of RMW read + retry dispatch frontier
        def run_rmw_model(
            *,
            enforce: bool,
            revoke_during_read: bool = False,
            revoke_after_first_attempt: bool = False,
            first_attempt_transient_err: bool = False,
        ) -> tuple[int, int, int]:
            authorized = True
            dispatches = 0
            unknown_outcomes = 0

            def recheck() -> int:
                return 0 if (not enforce or authorized) else -116  # -ESTALE

            # Pre-read fast-fail
            rc = recheck()
            if rc:
                return rc, dispatches, unknown_outcomes

            # Blocking ECRR read during RMW
            if revoke_during_read:
                authorized = False

            dispatched_any = False
            for attempt in range(3):
                rc = recheck()
                if rc:
                    if dispatched_any:
                        unknown_outcomes += 1
                    return rc, dispatches, unknown_outcomes
                dispatched_any = True
                dispatches += 1
                if attempt == 0 and first_attempt_transient_err:
                    if revoke_after_first_attempt:
                        authorized = False
                    continue
                return 0, dispatches, unknown_outcomes
            if dispatched_any:
                unknown_outcomes += 1
            return -5, dispatches, unknown_outcomes

        # Valid token dispatches once cleanly.
        self.assertEqual(run_rmw_model(enforce=True), (0, 1, 0))
        # Revocation during blocking RMW read blocks ACPICA entry completely.
        self.assertEqual(
            run_rmw_model(enforce=True, revoke_during_read=True),
            (-116, 0, 0),
        )
        # Revocation after attempt 0 transient failure prevents retry dispatch and records OutcomeUnknown.
        self.assertEqual(
            run_rmw_model(
                enforce=True,
                first_attempt_transient_err=True,
                revoke_after_first_attempt=True,
            ),
            (-116, 1, 1),
        )
        # Internal kernel safe-auto restore (enforce=False) always completes.
        self.assertEqual(
            run_rmw_model(enforce=False, revoke_during_read=True),
            (0, 1, 0),
        )



    def test_ucc02_acpi_shim_ioctl_origin_tgid_binding(self) -> None:
        """UCC-02: dead-man CLAIM/HEARTBEAT and manual fan writes must bind owner_tgid."""
        shim = (pathlib.Path(__file__).resolve().parents[2] / "kernel" / "uwcc-rs" / "src" / "acpi_shim.c").read_text(
            encoding="utf-8"
        )
        self.assertIn("#include <linux/pid.h>", shim)
        self.assertIn("struct pid *owner_tgid;", shim)
        self.assertIn("uwcc_deadman_clear_owner_locked(", shim)
        self.assertIn("uwcc_deadman.owner_tgid = get_pid(task_tgid(current));", shim)
        self.assertGreaterEqual(
            shim.count("uwcc_deadman.owner_tgid != task_tgid(current)"),
            3,
            "owner_tgid origin check must be enforced in heartbeat, manual-fan precheck, and ECRW frontier",
        )
        import re
        code_only = re.sub(r"/\*.*?\*/", "", shim, flags=re.S)
        code_only = re.sub(r"//.*", "", code_only)
        self.assertEqual(
            code_only.count("uwcc_deadman.owner_ctx = NULL;"),
            1,
            "all owner clears must go through uwcc_deadman_clear_owner_locked() so put_pid() is never leaked",
        )
        self.assertIn("put_pid(old_pid);", shim)


    def test_r6_01_resolve_wmi_module_path_and_decompress_arch_and_ubuntu(self) -> None:
        import gzip
        import tempfile

        with tempfile.TemporaryDirectory() as td:
            base = pathlib.Path(td)
            # 1. Arch layout: kernel/drivers/platform/wmi/wmi.ko.zst
            arch_root = base / "arch"
            arch_mod = arch_root / "kernel" / "drivers" / "platform" / "wmi" / "wmi.ko.zst"
            arch_mod.parent.mkdir(parents=True)
            arch_mod.write_bytes(b"fake-zst")
            self.assertEqual(RUNNER.resolve_wmi_module_path("7.3.0-arch1", (arch_root,)), arch_mod)

            # 2. Ubuntu 24.04 / LTS layout: kernel/drivers/platform/x86/wmi.ko.gz
            ubu_root = base / "ubuntu"
            ubu_mod = ubu_root / "kernel" / "drivers" / "platform" / "x86" / "wmi.ko.gz"
            ubu_mod.parent.mkdir(parents=True)
            payload = b"\x7fELF-fake-wmi-module"
            ubu_mod.write_bytes(gzip.compress(payload))
            resolved = RUNNER.resolve_wmi_module_path("6.8.0-generic", (ubu_root,))
            self.assertEqual(resolved, ubu_mod)
            self.assertEqual(RUNNER.decompress_kernel_module(resolved), payload)

            # 3. Raw .ko module
            raw_root = base / "raw"
            raw_mod = raw_root / "kernel" / "drivers" / "platform" / "x86" / "wmi.ko"
            raw_mod.parent.mkdir(parents=True)
            raw_mod.write_bytes(payload)
            resolved_raw = RUNNER.resolve_wmi_module_path("6.12.0-lts", (raw_root,))
            self.assertEqual(resolved_raw, raw_mod)
            self.assertEqual(RUNNER.decompress_kernel_module(resolved_raw), payload)

            # 4. modules.dep resolution takes precedence
            dep_root = base / "dep"
            dep_mod = dep_root / "kernel" / "drivers" / "custom" / "wmi.ko.gz"
            dep_mod.parent.mkdir(parents=True)
            dep_mod.write_bytes(gzip.compress(payload))
            (dep_root / "modules.dep").write_text(
                "kernel/drivers/custom/wmi.ko.gz:\n", encoding="utf-8"
            )
            self.assertEqual(RUNNER.resolve_wmi_module_path("7.3.0-custom", (dep_root,)), dep_mod)

    def test_run_driver_in_vm_rejects_excessive_timeout(self) -> None:
        import argparse
        ns = argparse.Namespace(kver="6.12.0-test", timeout=RUNNER.MAX_TIMEOUT_SECS + 1)
        with self.assertRaisesRegex(ValueError, "timeout must be an integer in 1..="):
            RUNNER.run_driver_in_vm(ns)

    def test_run_driver_in_vm_rejects_bool_and_nan_timeout(self) -> None:
        import argparse

        for bad in (True, False, float("nan"), float("inf"), 10.5):
            ns = argparse.Namespace(kver="6.12.0-test", timeout=bad)
            with self.assertRaisesRegex(ValueError, "timeout must be an integer in 1..="):
                RUNNER.run_driver_in_vm(ns)

    def test_guest_probe_results_capacity_covers_expected_tests(self) -> None:
        import re

        probe_src = (pathlib.Path(__file__).resolve().parent / "guest_probe.c").read_text(
            encoding="utf-8"
        )
        m = re.search(r"#define\s+MAX_TEST_RESULTS\s+(\d+)", probe_src)
        self.assertIsNotNone(m, "guest_probe.c must define MAX_TEST_RESULTS")
        capacity = int(m.group(1))
        self.assertGreaterEqual(
            capacity,
            len(RUNNER.EXPECTED_GUEST_TESTS),
            f"guest_probe.c MAX_TEST_RESULTS ({capacity}) < EXPECTED_GUEST_TESTS ({len(RUNNER.EXPECTED_GUEST_TESTS)})",
        )
        recorded = set(re.findall(r'record_result\("([^"]+)"', probe_src))
        missing = [t for t in RUNNER.EXPECTED_GUEST_TESTS if t not in recorded]
        self.assertEqual(missing, [], f"guest_probe.c missing record_result calls for: {missing}")

    def test_acpi_shim_single_workqueue_for_deadman_work(self) -> None:
        import re

        shim = (
            pathlib.Path(__file__).resolve().parents[2]
            / "kernel"
            / "uwcc-rs"
            / "src"
            / "acpi_shim.c"
        ).read_text(encoding="utf-8")
        # Strip C comments so benign comment updates never cause false positives.
        code_only = re.sub(r"/\*.*?\*/", "", shim, flags=re.S)
        code_only = re.sub(r"//.*", "", code_only)
        self.assertNotIn("system_freezable_wq", code_only)
        self.assertRegex(code_only, r"uwcc_deadman\.shutting_down\s*\|\|\s*uwcc_deadman\.suspending")

    def test_resolve_wmi_module_path_rejects_absolute_modules_dep_entry(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as td:
            td_path = pathlib.Path(td)
            outside = td_path / "outside"
            outside.mkdir()
            evil_mod = outside / "wmi.ko"
            evil_mod.write_bytes(b"evil")
            mod_root = td_path / "mods"
            mod_root.mkdir()
            (mod_root / "modules.dep").write_text(f"{evil_mod}:\n", encoding="utf-8")
            with self.assertRaises(FileNotFoundError):
                RUNNER.resolve_wmi_module_path("6.12.0-test", (mod_root,))



    def test_resolve_wmi_module_path_rejects_symlink_escape_outside_root(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            base = pathlib.Path(tmp)
            outside = base / "outside"
            outside.mkdir()
            outside_wmi = outside / "wmi.ko"
            outside_wmi.write_bytes(b"outside")

            mod_root = base / "modules" / "6.12.0-test"
            wmi_dir = mod_root / "kernel" / "drivers" / "platform" / "x86"
            wmi_dir.mkdir(parents=True)
            (wmi_dir / "wmi.ko").symlink_to(outside_wmi)
            (mod_root / "modules.dep").write_text(
                "kernel/drivers/platform/x86/wmi.ko:\n", encoding="utf-8"
            )

            valid_wmi = mod_root / "kernel" / "drivers" / "platform" / "wmi" / "wmi.ko.zst"
            valid_wmi.parent.mkdir(parents=True)
            valid_wmi.write_bytes(b"valid")

            resolved = RUNNER.resolve_wmi_module_path("6.12.0-test", module_roots=(mod_root,))
            self.assertEqual(resolved, valid_wmi)



    def test_resolve_wmi_module_path_fails_closed_on_fallback_symlink_escape(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            base = pathlib.Path(tmp)
            outside = base / "outside"
            outside.mkdir()
            secret = outside / "secret.zst"
            secret.write_bytes(b"secret")

            mod_root = base / "modules" / "6.12.0-test"
            wmi_dir = mod_root / "kernel" / "drivers" / "platform" / "wmi"
            wmi_dir.mkdir(parents=True)
            (wmi_dir / "wmi.ko.zst").symlink_to(secret)

            with self.assertRaises(FileNotFoundError):
                RUNNER.resolve_wmi_module_path("6.12.0-test", module_roots=(mod_root,))

    def test_validate_kver_rejects_dot_and_traversal(self) -> None:
        for bad in (".", "..", "../6.12.0", "6.12.0/../x", "6.12/0", "", "-6.12.0"):
            with self.assertRaises(ValueError):
                RUNNER._validate_kver(bad)
            with self.assertRaises(ValueError):
                RUNNER.resolve_wmi_module_path(bad, module_roots=None)
        RUNNER._validate_kver("6.12.0-arch1-1")

    def test_parse_and_verify_observer_log_rejects_oversized_file(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            big = pathlib.Path(tmp) / "obs.log"
            with big.open("wb") as fh:
                fh.truncate(RUNNER.MAX_OBS_LOG_BYTES + 1)
            with self.assertRaisesRegex(RuntimeError, "safety bound"):
                RUNNER.parse_and_verify_observer_log(big)

    def test_decompress_kernel_module_rejects_oversized_raw_and_gz_bomb(self) -> None:
        import gzip
        import tempfile

        orig_cap = RUNNER.MAX_KERNEL_MODULE_BYTES
        try:
            RUNNER.MAX_KERNEL_MODULE_BYTES = 64 * 1024
            with tempfile.TemporaryDirectory() as tmp:
                big_raw = pathlib.Path(tmp) / "wmi.ko"
                with big_raw.open("wb") as fh:
                    fh.truncate(RUNNER.MAX_KERNEL_MODULE_BYTES + 1)
                with self.assertRaisesRegex(RuntimeError, "safety bound"):
                    RUNNER.decompress_kernel_module(big_raw)

                bomb_gz = pathlib.Path(tmp) / "wmi.ko.gz"
                with gzip.open(bomb_gz, "wb") as gz_fh:
                    gz_fh.write(b"\x00" * (RUNNER.MAX_KERNEL_MODULE_BYTES + 1024))
                with self.assertRaisesRegex(RuntimeError, "safety bound"):
                    RUNNER.decompress_kernel_module(bomb_gz)
        finally:
            RUNNER.MAX_KERNEL_MODULE_BYTES = orig_cap

    def test_resolve_wmi_module_path_rejects_oversized_modules_dep(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            mod_root = pathlib.Path(tmp) / "6.12.0-test"
            mod_root.mkdir(parents=True)
            dep = mod_root / "modules.dep"
            with dep.open("wb") as fh:
                fh.truncate(RUNNER.MAX_MODULES_DEP_BYTES + 1)
            with self.assertRaisesRegex(RuntimeError, "safety bound"):
                RUNNER.resolve_wmi_module_path("6.12.0-test", module_roots=(mod_root,))

    def test_qmp_watcher_rejects_malformed_json_and_bad_greeting(self) -> None:
        import socket
        import tempfile
        import threading

        for payload, expected_err in (
            (b"NOT_JSON\n", "greeting is malformed JSON"),
            (b"{}\n", "JSON object containing 'QMP'"),
            (b'{"QMP": {}}\n{"event": "SUSPEND"\n', "malformed JSON payload"),
        ):
            with tempfile.TemporaryDirectory() as tmp:
                sock_path = pathlib.Path(tmp) / "qmp.sock"
                with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as srv:
                    srv.bind(str(sock_path))
                    srv.listen(1)
                    stop_ev = threading.Event()
                    qmp_state: dict[str, object] = {}
                    lock = threading.Lock()
                    t = threading.Thread(
                        target=RUNNER.qmp_suspend_wakeup_watcher,
                        args=(sock_path, stop_ev, qmp_state, lock),
                        daemon=True,
                    )
                    t.start()
                    try:
                        conn, _ = srv.accept()
                        with conn:
                            conn.sendall(payload)
                            t.join(timeout=5)
                    finally:
                        stop_ev.set()
                        t.join(timeout=5)
                    self.assertFalse(t.is_alive())
                self.assertIn(expected_err, str(qmp_state.get("error", "")))



    def test_decompress_cmd_bounded_valid_oversized_heavy_stderr_and_timeout(self) -> None:
        import subprocess
        import sys

        fake_mod = pathlib.Path("/tmp/fake.ko.zst")
        # Valid stdin->stdout round-trip
        out = RUNNER._decompress_cmd_bounded(
            [sys.executable, "-c", "import sys; sys.stdout.buffer.write(sys.stdin.buffer.read())"],
            fake_mod,
            input_bytes=b"hello-ko",
            timeout_s=5.0,
        )
        self.assertEqual(out, b"hello-ko")

        # Heavy stderr (>128 KiB) must not deadlock
        out2 = RUNNER._decompress_cmd_bounded(
            [
                sys.executable,
                "-c",
                "import sys; sys.stderr.buffer.write(b'E' * 200000); sys.stderr.buffer.flush(); sys.stdout.buffer.write(b'OK')",
            ],
            fake_mod,
            input_bytes=b"",
            timeout_s=5.0,
        )
        self.assertEqual(out2, b"OK")

        # Non-zero exit raises CalledProcessError
        with self.assertRaises(subprocess.CalledProcessError):
            RUNNER._decompress_cmd_bounded(
                [sys.executable, "-c", "import sys; sys.stderr.write('boom'); sys.exit(3)"],
                fake_mod,
                timeout_s=5.0,
            )

        # Oversized stdout rejected
        orig_cap = RUNNER.MAX_KERNEL_MODULE_BYTES
        try:
            RUNNER.MAX_KERNEL_MODULE_BYTES = 16
            with self.assertRaisesRegex(RuntimeError, "safety bound"):
                RUNNER._decompress_cmd_bounded(
                    [sys.executable, "-c", "import sys; sys.stdout.buffer.write(b'A' * 64)"],
                    fake_mod,
                    timeout_s=5.0,
                )
        finally:
            RUNNER.MAX_KERNEL_MODULE_BYTES = orig_cap

        # Timeout fires even when stdout never closes
        with self.assertRaises(subprocess.TimeoutExpired):
            RUNNER._decompress_cmd_bounded(
                [sys.executable, "-c", "import time; time.sleep(5)"],
                fake_mod,
                timeout_s=0.1,
            )

    def test_qmp_watcher_suspend_wakeup_quit_and_buffer_cap(self) -> None:
        import json
        import socket
        import tempfile
        import threading

        with tempfile.TemporaryDirectory() as tmp:
            sock_path = pathlib.Path(tmp) / "qmp.sock"
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as srv:
                srv.bind(str(sock_path))
                srv.listen(1)
                received_cmds: list[str] = []

                def server_thread() -> None:
                    conn, _ = srv.accept()
                    with conn:
                        conn.sendall(b'{"QMP": {"version": {"qemu": {}}}}\n')
                        buf = b""
                        while b"\n" not in buf:
                            buf += conn.recv(4096)
                        received_cmds.append(json.loads(buf.splitlines()[0])["execute"])
                        conn.sendall(b'{"return": {}}\n')
                        conn.sendall(b'{"event": "SUSPEND"}\n')
                        buf = b""
                        while b"\n" not in buf:
                            buf += conn.recv(4096)
                        received_cmds.append(json.loads(buf.splitlines()[0])["execute"])
                        conn.sendall(b'{"return": {}}\n')
                        conn.sendall(b'{"event": "WAKEUP"}\n')
                        conn.settimeout(2.0)
                        try:
                            buf = b""
                            while b"\n" not in buf:
                                chunk = conn.recv(4096)
                                if not chunk:
                                    break
                                buf += chunk
                            if buf:
                                received_cmds.append(json.loads(buf.splitlines()[0])["execute"])
                                conn.sendall(b'{"return": {}}\n')
                        except OSError:
                            pass

                t = threading.Thread(target=server_thread, daemon=True)
                t.start()
                lock = threading.Lock()
                state = {
                    "suspend_observed": False,
                    "wakeup_observed": False,
                    "request_quit": False,
                    "error": None,
                }
                stop_ev = threading.Event()
                wt = threading.Thread(
                    target=RUNNER.qmp_suspend_wakeup_watcher,
                    args=(sock_path, stop_ev, state, lock, 5.0, 0.01),
                    daemon=True,
                )
                wt.start()
                try:
                    deadline = time.monotonic() + 5.0
                    while time.monotonic() < deadline:
                        with lock:
                            if state["wakeup_observed"]:
                                state["request_quit"] = True
                                break
                        time.sleep(0.02)
                    wt.join(timeout=5.0)
                    t.join(timeout=5.0)
                finally:
                    stop_ev.set()
                    wt.join(timeout=5.0)
                    t.join(timeout=5.0)
                self.assertFalse(wt.is_alive())
                self.assertFalse(t.is_alive())
                self.assertIsNone(state["error"])
                self.assertTrue(state["suspend_observed"])
                self.assertTrue(state["wakeup_observed"])
                self.assertIn("qmp_capabilities", received_cmds)
                self.assertIn("system_wakeup", received_cmds)
                self.assertIn("quit", received_cmds)

            # Verify MAX_QMP_BUF_BYTES overflow guard records buffer exceeded error.
            orig_cap = RUNNER.MAX_QMP_BUF_BYTES
            try:
                RUNNER.MAX_QMP_BUF_BYTES = 64
                sock_path2 = pathlib.Path(tmp) / "qmp_cap.sock"
                with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as srv2:
                    srv2.bind(str(sock_path2))
                    srv2.listen(1)

                    def cap_server() -> None:
                        conn2, _ = srv2.accept()
                        with conn2:
                            conn2.sendall(b"X" * 128)

                    t2 = threading.Thread(target=cap_server, daemon=True)
                    t2.start()
                    state2 = {
                        "suspend_observed": False,
                        "wakeup_observed": False,
                        "request_quit": False,
                        "error": None,
                    }
                    stop_ev2 = threading.Event()
                    wt2 = threading.Thread(
                        target=RUNNER.qmp_suspend_wakeup_watcher,
                        args=(sock_path2, stop_ev2, state2, threading.Lock(), 5.0),
                        daemon=True,
                    )
                    wt2.start()
                    try:
                        wt2.join(timeout=5.0)
                        t2.join(timeout=5.0)
                    finally:
                        stop_ev2.set()
                        wt2.join(timeout=5.0)
                        t2.join(timeout=5.0)
                    self.assertFalse(wt2.is_alive())
                    self.assertFalse(t2.is_alive())
                    self.assertIn("buffer exceeded", str(state2["error"]))
            finally:
                RUNNER.MAX_QMP_BUF_BYTES = orig_cap

    def test_escape_qemu_opt_and_nonblock_dir_rejection(self) -> None:
        import os
        import tempfile
        self.assertEqual(RUNNER._escape_qemu_opt("/tmp/a,b/c.aml"), "/tmp/a,,b/c.aml")
        with self.assertRaisesRegex(RuntimeError, "newline"):
            RUNNER._escape_qemu_opt("/tmp/a\nb")
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaisesRegex(RuntimeError, "not a regular file"):
                RUNNER.sha256_file(pathlib.Path(tmp))
            if hasattr(os, "mkfifo"):
                fifo = pathlib.Path(tmp) / "pipe.fifo"
                os.mkfifo(fifo)
                with self.assertRaisesRegex(RuntimeError, "not a regular file"):
                    RUNNER.sha256_file(fifo)

    def test_resolve_wmi_module_path_skips_nul_byte_in_modules_dep(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            mod_root = pathlib.Path(tmp) / "6.12.0-test"
            custom_dir = mod_root / "kernel" / "drivers" / "custom"
            custom_dir.mkdir(parents=True)
            valid_mod = custom_dir / "wmi.ko"
            valid_mod.write_bytes(b"valid")
            (mod_root / "modules.dep").write_bytes(
                b"kernel/drivers/platform/\x00evil/wmi.ko:\n"
                b"kernel/drivers/custom/wmi.ko:\n"
            )
            resolved = RUNNER.resolve_wmi_module_path("6.12.0-test", module_roots=(mod_root,))
            self.assertEqual(resolved, valid_mod)

    def test_decompress_cmd_bounded_closes_pipes_enforces_cap_and_timeout(self) -> None:
        import gc
        import subprocess
        import sys
        import warnings

        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always", ResourceWarning)
            out = RUNNER._decompress_cmd_bounded(
                [sys.executable, "-c", "import sys; sys.stdout.buffer.write(b'ok')"],
                pathlib.Path("/dev/null"),
                max_bytes=16,
                timeout_s=5.0,
            )
            self.assertEqual(out, b"ok")
            gc.collect()

            with self.assertRaisesRegex(RuntimeError, "safety bound"):
                RUNNER._decompress_cmd_bounded(
                    [sys.executable, "-c", "import sys; sys.stdout.buffer.write(b'x' * 64)"],
                    pathlib.Path("/dev/null"),
                    max_bytes=16,
                    timeout_s=5.0,
                )
            gc.collect()

            with self.assertRaises(subprocess.TimeoutExpired):
                RUNNER._decompress_cmd_bounded(
                    [sys.executable, "-c", "import time; time.sleep(5)"],
                    pathlib.Path("/dev/null"),
                    input_bytes=b"payload" * 128,
                    max_bytes=16,
                    timeout_s=0.1,
                )
            gc.collect()

            out_stdin = RUNNER._decompress_cmd_bounded(
                [sys.executable, "-c", "import sys; sys.stdout.buffer.write(sys.stdin.buffer.read())"],
                pathlib.Path("/dev/null"),
                input_bytes=b"hello-stdin",
                max_bytes=64,
                timeout_s=5.0,
            )
            self.assertEqual(out_stdin, b"hello-stdin")
            gc.collect()

            with self.assertRaisesRegex(RuntimeError, "safety bound"):
                RUNNER._decompress_cmd_bounded(
                    [sys.executable, "-c", "import sys; sys.stdout.buffer.write(b'y' * 64)"],
                    pathlib.Path("/dev/null"),
                    input_bytes=b"z" * 1024,
                    max_bytes=16,
                    timeout_s=5.0,
                )
            gc.collect()

        res_warnings = [w for w in caught if issubclass(w.category, ResourceWarning)]
        self.assertEqual(res_warnings, [], f"unexpected ResourceWarning(s): {res_warnings}")

    def test_write_report_atomic_rejects_symlink_ancestor_before_mkdir(self):
        """R9-53-P2-1: symlinked ancestor directory must be rejected before mkdir."""
        with tempfile.TemporaryDirectory() as td:
            base = pathlib.Path(td)
            outside = base / "outside"
            outside.mkdir()
            link_dir = base / "link_dir"
            link_dir.symlink_to(outside)
            target = link_dir / "nested" / "report.json"
            with self.assertRaises(RuntimeError) as ctx:
                RUNNER._write_report_atomic(target, '{"ok": true}')
            self.assertIn("symlink", str(ctx.exception).lower())
            self.assertFalse((outside / "nested").exists())

    def test_qmp_watcher_records_error_on_unterminated_trailing_frame(self):
        """R9-53-P3-1: EOF with unterminated trailing JSON frame must set qmp_state['error']."""
        import socket
        import threading

        with tempfile.TemporaryDirectory() as td:
            sock_path = pathlib.Path(td) / "qmp.sock"
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as unix_srv:
                unix_srv.bind(str(sock_path))
                unix_srv.listen(1)

                def _server():
                    conn, _ = unix_srv.accept()
                    with conn:
                        conn.sendall(b'{"QMP": {"version": {}}}\n')
                        _ = conn.recv(4096)
                        conn.sendall(b'{"return": {}}\n')
                        # Send unterminated trailing frame without newline and close
                        conn.sendall(b'{"event": "SUSPEND"')

                t = threading.Thread(target=_server, daemon=True)
                t.start()
                stop_ev = threading.Event()
                qmp_state = {
                    "connected": False,
                    "suspended": False,
                    "wakeup_sent": False,
                    "error": None,
                }
                RUNNER.qmp_suspend_wakeup_watcher(
                    qmp_sock=sock_path,
                    stop_ev=stop_ev,
                    qmp_state=qmp_state,
                    state_lock=threading.Lock(),
                    connect_timeout_s=2.0,
                )
                t.join(timeout=2.0)
            self.assertIsNotNone(qmp_state["error"])
            self.assertIn("unterminated", qmp_state["error"].lower())

    def test_open_parent_dir_nofollow_nested_mkdir_and_symlink_race(self):
        """R8-55-P3-1 / R9-55-P3-1 / R9-55-P3-2 / R9-55-P3-3 coverage."""

        with tempfile.TemporaryDirectory() as td:
            base = pathlib.Path(td)
            # 1. Nested missing directories are created via dir_fd
            nested_report = base / "a" / "b" / "report.json"
            RUNNER._write_report_atomic(nested_report, '{"nested": true}')
            self.assertEqual(nested_report.read_text(encoding="utf-8"), '{"nested": true}')

            # 2. Direct O_NOFOLLOW rejection on symlink component
            outside = base / "outside"
            outside.mkdir()
            link_dir = base / "link_dir"
            link_dir.symlink_to(outside)
            with self.assertRaisesRegex(RuntimeError, "symlink"):
                RUNNER._open_parent_dir_nofollow(link_dir)

            # 3. Race between FileNotFoundError and os.mkdir where another actor plants a symlink
            real_mkdir = os.mkdir

            def _raced_mkdir(path, mode=0o777, *, dir_fd=None):
                if path == "race_dir":
                    os.symlink(str(outside), "race_dir", dir_fd=dir_fd)
                    raise FileExistsError()
                return real_mkdir(path, mode, dir_fd=dir_fd)

            with unittest.mock.patch.object(RUNNER.os, "mkdir", side_effect=_raced_mkdir):
                with self.assertRaisesRegex(RuntimeError, "symlink"):
                    RUNNER._open_parent_dir_nofollow(base / "race_dir")

            # 4. Invalid report filenames are rejected
            for bad in (pathlib.Path("/"), pathlib.Path("."), pathlib.Path("..")):
                with self.assertRaises(RuntimeError):
                    RUNNER._write_report_atomic(bad, "{}")

            # 5. Direct O_NOFOLLOW in decompress_kernel_module rejects symlinked module
            real_mod = outside / "wmi.ko"
            real_mod.write_bytes(b"ELF")
            sym_mod = base / "wmi.ko"
            sym_mod.symlink_to(real_mod)
            with self.assertRaises(OSError) as cm:
                RUNNER.decompress_kernel_module(sym_mod)
            self.assertEqual(cm.exception.errno, errno.ELOOP)

    def test_write_report_atomic_closes_fd_on_fdopen_failure(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            out_path = pathlib.Path(td) / "report.json"
            opened_fds: list[int] = []
            closed_fds: list[int] = []
            real_open = os.open
            real_close = os.close

            def _track_open(path, flags, mode=0o777, *, dir_fd=None):
                fd = real_open(path, flags, mode, dir_fd=dir_fd)
                if str(path).startswith(".report.json.tmp."):
                    opened_fds.append(fd)
                return fd

            def _track_close(fd):
                if opened_fds:
                    closed_fds.append(fd)
                return real_close(fd)

            with unittest.mock.patch.object(RUNNER.os, "open", side_effect=_track_open),                  unittest.mock.patch.object(RUNNER.os, "close", side_effect=_track_close),                  unittest.mock.patch.object(RUNNER.os, "fdopen", side_effect=OSError("fdopen failed")):
                with self.assertRaisesRegex(OSError, "fdopen failed"):
                    RUNNER._write_report_atomic(out_path, "{}")
            self.assertEqual(len(opened_fds), 1)
            self.assertEqual(closed_fds.count(opened_fds[0]), 1)
            with self.assertRaises(OSError) as cm:
                os.fstat(opened_fds[0])
            self.assertEqual(cm.exception.errno, errno.EBADF)
            self.assertEqual(list(pathlib.Path(td).iterdir()), [])

    def test_write_report_atomic_no_double_close_on_replace_failure(self) -> None:
        """R8 OBS-3: once os.fdopen takes ownership, os.replace failure must not double-close fd."""
        with tempfile.TemporaryDirectory() as td:
            out_path = pathlib.Path(td) / "report.json"
            opened_fds: list[int] = []
            closed_fds: list[int] = []
            real_open = os.open
            real_close = os.close

            def _track_open(path, flags, mode=0o777, *, dir_fd=None):
                fd = real_open(path, flags, mode, dir_fd=dir_fd)
                if str(path).startswith(".report.json.tmp."):
                    opened_fds.append(fd)
                return fd

            def _track_close(fd):
                if opened_fds:
                    closed_fds.append(fd)
                return real_close(fd)

            with unittest.mock.patch.object(RUNNER.os, "open", side_effect=_track_open), \
                 unittest.mock.patch.object(RUNNER.os, "close", side_effect=_track_close), \
                 unittest.mock.patch.object(RUNNER.os, "replace", side_effect=OSError("replace failed")):
                with self.assertRaisesRegex(OSError, "replace failed"):
                    RUNNER._write_report_atomic(out_path, "{}")
            self.assertEqual(len(opened_fds), 1)
            self.assertNotIn(opened_fds[0], closed_fds)
            self.assertEqual(list(pathlib.Path(td).iterdir()), [])


    def test_resolve_qemu_empty_explicit_fails_closed_and_share_decoupled(self) -> None:
        with self.assertRaisesRegex(RuntimeError, "must not be empty"):
            RUNNER.resolve_qemu("")
        with tempfile.TemporaryDirectory() as td:
            prefix = pathlib.Path(td) / "bundled_qemu"
            bin_dir = prefix / "bin"
            share_dir = prefix / "share" / "qemu"
            bin_dir.mkdir(parents=True)
            share_dir.mkdir(parents=True)
            fake_qemu = bin_dir / "qemu-system-x86_64"
            fake_qemu.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            fake_qemu.chmod(0o755)
            # No lib/ directory exists, yet share/qemu must still be wired via -L.
            cand, _env, extra = RUNNER.resolve_qemu(str(fake_qemu))
            self.assertEqual(cand, fake_qemu)
            self.assertEqual(extra, ["-L", str(share_dir)])
            with unittest.mock.patch.dict(os.environ, {"QEMU_BIN": str(fake_qemu)}, clear=False):
                cand2, _env2, extra2 = RUNNER.resolve_qemu(None)
                self.assertEqual(cand2, fake_qemu)
                self.assertEqual(extra2, ["-L", str(share_dir)])

    def test_discover_elf_deps_uses_c_locale_and_strips_ld_vars(self) -> None:
        import subprocess
        captured_env: dict[str, str] = {}

        def _fake_run(cmd, *, capture_output, text, timeout, env=None):
            nonlocal captured_env
            captured_env = dict(env or {})
            return subprocess.CompletedProcess(
                cmd, 0, stdout="\tnot a dynamic executable\n", stderr=""
            )

        with unittest.mock.patch.dict(
            os.environ,
            {
                "LC_ALL": "fr_FR.UTF-8",
                "LANG": "de_DE.UTF-8",
                "LD_PRELOAD": "/tmp/evil.so",
                "LD_LIBRARY_PATH": "/tmp/evil_lib",
                "LD_AUDIT": "/tmp/audit.so",
            },
            clear=False,
        ), unittest.mock.patch.object(RUNNER.subprocess, "run", side_effect=_fake_run):
            deps = RUNNER.discover_elf_deps(pathlib.Path("/bin/true"))
        self.assertEqual(deps, [])
        self.assertEqual(captured_env.get("LC_ALL"), "C")
        self.assertEqual(captured_env.get("LANG"), "C")
        self.assertNotIn("LD_PRELOAD", captured_env)
        self.assertNotIn("LD_LIBRARY_PATH", captured_env)
        self.assertNotIn("LD_AUDIT", captured_env)

    def test_is_wmi_builtin_detects_modules_builtin_and_kconfig(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            mod_root = pathlib.Path(td) / "6.12.0-builtin"
            mod_root.mkdir()
            (mod_root / "modules.builtin").write_text(
                "kernel/drivers/platform/x86/wmi.ko\n", encoding="utf-8"
            )
            self.assertTrue(RUNNER.is_wmi_builtin("6.12.0-builtin", module_roots=(mod_root,)))

            mod_root2 = pathlib.Path(td) / "6.12.0-kcfg"
            kdir2 = mod_root2 / "build"
            kdir2.mkdir(parents=True)
            (kdir2 / ".config").write_text("CONFIG_ACPI_WMI=y\n", encoding="utf-8")
            self.assertTrue(
                RUNNER.is_wmi_builtin("6.12.0-kcfg", module_roots=(mod_root2,), kdir=kdir2)
            )
            self.assertFalse(
                RUNNER.is_wmi_builtin("6.12.0-none", module_roots=(pathlib.Path(td) / "missing",))
            )

    def test_build_guest_initramfs_supports_loadable_and_builtin_wmi(self) -> None:
        for with_wmi in (True, False):
            with tempfile.TemporaryDirectory() as td:
                wd = pathlib.Path(td)
                fake_bin = wd / "fake_bin"
                fake_bin.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
                fake_bin.chmod(0o755)
                uwcc_ko = wd / "uwcc_rs.ko"
                uwcc_ko.write_bytes(b"UWCC")
                wmi_ko = wd / "wmi.ko" if with_wmi else None
                if wmi_ko is not None:
                    wmi_ko.write_bytes(b"WMI")

                with unittest.mock.patch.object(RUNNER, "resolve_busybox", return_value=fake_bin), \
                     unittest.mock.patch.object(RUNNER.shutil, "which", return_value=str(fake_bin)), \
                     unittest.mock.patch.object(RUNNER, "discover_elf_deps", return_value=[]), \
                     unittest.mock.patch.object(RUNNER, "create_cpio_newc", side_effect=lambda _s, out: out.write_bytes(b"cpio")):
                    out = RUNNER.build_guest_initramfs(wd, uwcc_ko, wmi_ko, fake_bin)
                self.assertTrue(out.is_file())
                init_text = (wd / "initramfs_root" / "init").read_text(encoding="utf-8")
                if with_wmi:
                    self.assertTrue((wd / "initramfs_root" / "lib" / "modules" / "wmi.ko").is_file())
                    self.assertIn("insmod /lib/modules/wmi.ko", init_text)
                else:
                    self.assertFalse((wd / "initramfs_root" / "lib" / "modules" / "wmi.ko").exists())
                    self.assertIn("[ -d /sys/bus/wmi ]", init_text)

    def test_check_dmesg_and_serial_tail_searches_end_marker_after_begin(self) -> None:
        serial_ok = (
            "===UWCC_DRIVER_VM_DMESG_END=== stray before begin\n"
            "===UWCC_DRIVER_VM_DMESG_BEGIN===\n"
            "clean kernel log\n"
            "===UWCC_DRIVER_VM_DMESG_END===\n"
            "clean shutdown\n"
        )
        self.assertIn("clean kernel log", RUNNER.check_dmesg_and_serial_tail(serial_ok))
        serial_bad_tail = (
            "===UWCC_DRIVER_VM_DMESG_END=== stray\n"
            "===UWCC_DRIVER_VM_DMESG_BEGIN===\n"
            "clean kernel log\n"
            "===UWCC_DRIVER_VM_DMESG_END===\n"
            "Kernel panic - not syncing\n"
        )
        with self.assertRaisesRegex(RuntimeError, "serial tail"):
            RUNNER.check_dmesg_and_serial_tail(serial_bad_tail)

    def test_parse_guest_report_rejects_malformed_duplicates_and_extra_failures(self) -> None:
        import json
        with self.assertRaisesRegex(RuntimeError, "JSON object"):
            RUNNER.parse_guest_report("[]")
        with self.assertRaisesRegex(RuntimeError, "not an object"):
            RUNNER.parse_guest_report(json.dumps({"all_passed": True, "tests": ["bad"]}))
        valid_tests = [{"name": n, "passed": True} for n in RUNNER.EXPECTED_GUEST_TESTS]
        parsed = RUNNER.parse_guest_report(json.dumps({"all_passed": True, "tests": valid_tests}))
        self.assertTrue(parsed["all_passed"])
        dup_tests = valid_tests + [{"name": RUNNER.EXPECTED_GUEST_TESTS[0], "passed": True}]
        with self.assertRaisesRegex(RuntimeError, "duplicate test name"):
            RUNNER.parse_guest_report(json.dumps({"all_passed": True, "tests": dup_tests}))
        extra_fail = valid_tests + [{"name": "unexpected_extra_test", "passed": False}]
        with self.assertRaisesRegex(RuntimeError, "guest test failed"):
            RUNNER.parse_guest_report(json.dumps({"all_passed": True, "tests": extra_fail}))

    def test_resolve_wmi_module_path_rejects_intra_root_symlink(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            mod_root = pathlib.Path(tmp) / "modules" / "6.12.0-test"
            wmi_dir = mod_root / "kernel" / "drivers" / "platform" / "wmi"
            wmi_dir.mkdir(parents=True)
            real_mod = wmi_dir / "real_wmi.ko"
            real_mod.write_bytes(b"real")
            (wmi_dir / "wmi.ko").symlink_to(real_mod)
            (mod_root / "modules.dep").write_text(
                "kernel/drivers/platform/wmi/wmi.ko:\n", encoding="utf-8"
            )
            with self.assertRaises(FileNotFoundError):
                RUNNER.resolve_wmi_module_path("6.12.0-test", module_roots=(mod_root,))

    def test_discover_elf_deps_handles_malformed_arrow_lines(self) -> None:
        fake_res = unittest.mock.Mock(
            returncode=0,
            stdout="\tlibfoo.so => \n\t => \n\t => /nonexistent/libbar.so (0x1234)\n",
            stderr="",
        )
        with unittest.mock.patch.object(RUNNER.subprocess, "run", return_value=fake_res):
            deps = RUNNER.discover_elf_deps(pathlib.Path("/bin/true"))
        self.assertEqual(deps, [])


    def test_discover_elf_deps_rejects_traversal_and_directories(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = pathlib.Path(tmp)
            real_so = tmp_dir / "libok.so"
            real_so.write_bytes(b"ELF")
            traversal = f"{tmp_dir}/sub/../libok.so"
            (tmp_dir / "sub").mkdir()
            fake_res = unittest.mock.Mock(
                returncode=0,
                stdout=(
                    f"\tlibbad.so => {traversal} (0x1)\n"
                    f"\tlibdir.so => {tmp_dir} (0x2)\n"
                    f"\tlibok.so => {real_so} (0x3)\n"
                ),
                stderr="",
            )
            with unittest.mock.patch.object(RUNNER.subprocess, "run", return_value=fake_res):
                deps = RUNNER.discover_elf_deps(pathlib.Path("/bin/true"))
            self.assertEqual(deps, [(real_so, str(real_so).lstrip("/"))])

    def test_decompress_kernel_module_rejects_intermediate_dir_symlink(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = pathlib.Path(tmp).resolve()
            real_dir = tmp_path / "real"
            real_dir.mkdir()
            ko = real_dir / "wmi.ko"
            ko.write_bytes(b"ELF_MOD")
            link_dir = tmp_path / "link_dir"
            link_dir.symlink_to(real_dir)
            with self.assertRaises(RuntimeError):
                RUNNER.decompress_kernel_module(link_dir / "wmi.ko")

    def test_usrmerge_symlinked_module_root_resolves_wmi_and_builtin(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            base = pathlib.Path(tmp).resolve()
            usr_lib = base / "usr" / "lib" / "modules" / "6.12.0-usrmerge"
            wmi_dir = usr_lib / "kernel" / "drivers" / "platform" / "wmi"
            wmi_dir.mkdir(parents=True)
            ko = wmi_dir / "wmi.ko"
            ko.write_bytes(b"ELF_WMI")
            (usr_lib / "modules.dep").write_text(
                "kernel/drivers/platform/wmi/wmi.ko:\n", encoding="utf-8"
            )
            (usr_lib / "modules.builtin").write_text(
                "kernel/drivers/platform/wmi/wmi.ko\n", encoding="utf-8"
            )
            # Simulate usrmerge /lib -> usr/lib symlink
            (base / "lib").symlink_to(base / "usr" / "lib")
            symlinked_root = base / "lib" / "modules" / "6.12.0-usrmerge"
            resolved = RUNNER.resolve_wmi_module_path(
                "6.12.0-usrmerge", module_roots=(symlinked_root,)
            )
            self.assertEqual(resolved, ko.resolve())
            self.assertTrue(
                RUNNER.is_wmi_builtin(
                    "6.12.0-usrmerge", module_roots=(symlinked_root,)
                )
            )


if __name__ == "__main__":
    unittest.main()
