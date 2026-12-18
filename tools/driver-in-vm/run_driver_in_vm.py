#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Reproducible clean-room Driver-in-VM runner for uwcc-rs (STAND.DRIVER / ADR-16)."""

from __future__ import annotations

import argparse
import errno
import gzip
import io
import secrets
import selectors
import hashlib
import json
import os
import stat
import pathlib
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any

REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent.parent
ASL_PATH = pathlib.Path(__file__).resolve().parent / "uwcc_vm_ssdt.asl"
PROBE_C_PATH = pathlib.Path(__file__).resolve().parent / "guest_probe.c"
UWCC_MOD_SRC = REPO_ROOT / "kernel" / "uwcc-rs"
EXPECTED_GUEST_TESTS = (
    "probe_and_info",
    "hwmon_telemetry",
    "ioctl_ec_smrw_pwup_wmi_gpu_mux",
    "deadman_c03_timeout",
    "deadman_sigkill_restore",
    "deadman_foreign_tgid_rejected",
    "pm_suspend_resume_restore",
    "f14_non_boost_and_tcc_no_deadman",
)
KVER_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._+-]*$")


def _validate_kver(kver: str) -> None:
    if not isinstance(kver, str) or not KVER_RE.fullmatch(kver) or ".." in kver:
        raise ValueError(f"invalid kernel version string: {kver!r}")

OBS_LINE_RE = re.compile(r"^UWCC_OBS:([A-Z]) ([0-9A-F]{4}) ([0-9A-F]{4})$")
MAX_TIMEOUT_SECS = 600
MAX_SERIAL_LINES = 200_000
MAX_SERIAL_BYTES = 32 * 1024 * 1024
MAX_OBS_LOG_BYTES = 16 * 1024 * 1024
DMESG_BAD_PATTERNS = [
    "BUG:",
    "Oops:",
    "WARNING: CPU:",
    "Call Trace:",
    "general protection fault",
    "BUG: KASAN:",
    "BUG: KCSAN:",
    "UBSAN:",
    "KFENCE:",
    "KMSAN:",
    "ACPI Error:",
    "AE_AML_",
    "detected stalls",
    "blocked for more than",
    "possible circular locking",
    "lockdep_rcu_suspicious",
    "soft lockup",
    "hard LOCKUP",
    "BUG: sleeping function",
    "slab-out-of-bounds",
    "use-after-free",
    "Kernel panic",
    "INFO: possible irq lock inversion",
    "INFO: inconsistent lock state",
    "INFO: suspicious RCU usage",
    "BUG: unable to handle",
    "NULL pointer dereference",
]
DMESG_BAD_RE = re.compile("|".join(re.escape(p) for p in DMESG_BAD_PATTERNS))
MAX_QMP_BUF_BYTES = 1024 * 1024
MAX_QMP_MESSAGES = 1000


def _open_regular_file_nonblock(
    path: pathlib.Path, *, label: str = "file", nofollow: bool = False
):
    flags = os.O_RDONLY | getattr(os, "O_NONBLOCK", 0)
    if nofollow and hasattr(os, "O_NOFOLLOW"):
        flags |= os.O_NOFOLLOW
    if nofollow:
        if not path.name or path.name in (".", ".."):
            raise RuntimeError(f"invalid {label} path: {path}")
        parent_fd = _open_parent_dir_nofollow(path.parent, create_missing=False)
        try:
            fd = os.open(path.name, flags, dir_fd=parent_fd)
        finally:
            os.close(parent_fd)
    else:
        fd = os.open(str(path), flags)
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise RuntimeError(f"{label} {path} is not a regular file")
        fh = os.fdopen(fd, "rb")
    except BaseException:
        os.close(fd)
        raise
    return fh, st


def _escape_qemu_opt(value: str) -> str:
    if "\n" in value or "\r" in value:
        raise RuntimeError(f"QEMU option value contains newline: {value!r}")
    return value.replace(",", ",,")


def sha256_file(path: pathlib.Path) -> str:
    h = hashlib.sha256()
    fh, _ = _open_regular_file_nonblock(path, label="file")
    with fh:
        while chunk := fh.read(65536):
            h.update(chunk)
    return h.hexdigest()


def resolve_qemu(explicit: str | None) -> tuple[pathlib.Path, dict[str, str], list[str]]:
    env = os.environ.copy()
    candidates: list[pathlib.Path] = []
    if explicit is not None:
        if not explicit.strip():
            raise RuntimeError("explicit --qemu binary path must not be empty")
        cand = pathlib.Path(explicit)
        if not (cand.is_file() and os.access(cand, os.X_OK)):
            raise RuntimeError(f"explicit --qemu binary not found or not executable: {explicit}")
        candidates.append(cand)
    else:
        env_q = os.environ.get("QEMU_BIN")
        if env_q:
            cand = pathlib.Path(env_q)
            if not (cand.is_file() and os.access(cand, os.X_OK)):
                raise RuntimeError(f"$QEMU_BIN binary not found or not executable: {env_q}")
            candidates.append(cand)
        else:
            on_path = shutil.which("qemu-system-x86_64")
            if on_path:
                candidates.append(pathlib.Path(on_path))

    for cand in candidates:
        if cand.is_file() and os.access(cand, os.X_OK):
            extra_args: list[str] = []
            # If using bundled non-system host-tools QEMU, point LD_LIBRARY_PATH and -L to sibling dirs.
            prefix = cand.resolve().parent.parent
            lib_dir = prefix / "lib"
            qemu_lib_dir = lib_dir / "qemu"
            share_qemu = prefix / "share" / "qemu"
            if prefix not in (pathlib.Path("/usr"), pathlib.Path("/")):
                if lib_dir.is_dir():
                    ld_parts = [str(lib_dir)]
                    if qemu_lib_dir.is_dir():
                        ld_parts.append(str(qemu_lib_dir))
                    if env.get("LD_LIBRARY_PATH"):
                        ld_parts.append(env["LD_LIBRARY_PATH"])
                    env["LD_LIBRARY_PATH"] = ":".join(ld_parts)
                if share_qemu.is_dir():
                    extra_args.extend(["-L", str(share_qemu)])
            return cand, env, extra_args

    raise RuntimeError("qemu-system-x86_64 not found via --qemu, $QEMU_BIN, or $PATH")


def resolve_busybox() -> pathlib.Path:
    for p in (
        pathlib.Path("/usr/lib/initcpio/busybox"),
        pathlib.Path(shutil.which("busybox") or ""),
    ):
        if p.is_file() and os.access(p, os.X_OK):
            return p
    raise RuntimeError("busybox binary not found")


def discover_elf_deps(binary: pathlib.Path) -> list[tuple[pathlib.Path, str]]:
    ldd_env = {k: v for k, v in os.environ.items() if not k.startswith("LD_")}
    ldd_env["LC_ALL"] = "C"
    ldd_env["LANG"] = "C"
    res = subprocess.run(["ldd", str(binary)], capture_output=True, text=True, timeout=15, env=ldd_env)
    combined = f"{res.stdout}\n{res.stderr}"
    if "not a dynamic executable" in combined or "statically linked" in combined:
        return []
    if res.returncode != 0:
        raise RuntimeError(f"ldd failed for {binary} (rc={res.returncode}): {combined.strip()}")
    out = res.stdout
    deps: list[tuple[pathlib.Path, str]] = []
    seen_targets: set[str] = set()
    for line in out.splitlines():
        line = line.strip()
        if not line or "linux-vdso" in line:
            continue
        if "not found" in line:
            raise RuntimeError(f"unresolved shared library for {binary}: {line}")
        paths_to_add: list[str] = []
        if "=>" in line:
            lhs, rhs = line.split("=>", 1)
            lhs_tokens = lhs.strip().split()
            rhs_tokens = rhs.strip().split()
            if lhs_tokens and lhs_tokens[0].startswith("/"):
                paths_to_add.append(lhs_tokens[0])
            if rhs_tokens and rhs_tokens[0].startswith("/"):
                paths_to_add.append(rhs_tokens[0])
        else:
            tokens = line.split()
            if tokens:
                paths_to_add.append(tokens[0])
        for path_part in paths_to_add:
            p = pathlib.Path(path_part)
            if not p.is_absolute() or not p.is_file():
                continue
            if ".." in pathlib.PurePosixPath(path_part).parts:
                continue
            guest_path = path_part.lstrip("/")
            if not guest_path:
                continue
            if guest_path not in seen_targets:
                seen_targets.add(guest_path)
                deps.append((p, guest_path))
    return deps


def create_cpio_newc(staging: pathlib.Path, out_gz: pathlib.Path) -> None:
    rel_paths: list[str] = []
    for root, dirs, files in os.walk(staging):
        dirs.sort()
        files.sort()
        rel_root = pathlib.Path(root).relative_to(staging)
        if str(rel_root) != ".":
            rel_paths.append(str(rel_root))
        for name in files:
            rel_paths.append(str(rel_root / name) if str(rel_root) != "." else name)
        for dname in dirs:
            p = pathlib.Path(root) / dname
            if p.is_symlink():
                rel_paths.append(str(rel_root / dname) if str(rel_root) != "." else dname)
    # Deduplicate preserving order
    ordered = list(dict.fromkeys(["."] + rel_paths))
    cpio_input = "\n".join(ordered) + "\n"
    cpio_bytes = subprocess.check_output(
        ["cpio", "-o", "-H", "newc", "--quiet"],
        cwd=staging,
        input=cpio_input.encode("utf-8"),
        timeout=60,
    )
    with out_gz.open("wb") as raw_f:
        with gzip.GzipFile(filename="", mode="wb", fileobj=raw_f, compresslevel=1, mtime=0) as gz:
            gz.write(cpio_bytes)


def build_guest_initramfs(
    workdir: pathlib.Path,
    uwcc_ko: pathlib.Path,
    wmi_ko: pathlib.Path | None,
    guest_probe: pathlib.Path,
) -> pathlib.Path:
    rootfs = workdir / "initramfs_root"
    for d in ("bin", "sbin", "dev", "proc", "sys", "usr/bin", "usr/lib", "lib/modules"):
        (rootfs / d).mkdir(parents=True, exist_ok=True)

    busybox = resolve_busybox()
    bb_dst = rootfs / "bin" / "busybox"
    shutil.copy2(busybox, bb_dst)
    bb_dst.chmod(0o755)
    for tool in (
        "sh",
        "dmesg",
        "poweroff",
        "cat",
        "ls",
        "sleep",
        "grep",
        "echo",
        "mkdir",
    ):
        link = rootfs / "bin" / tool
        if not link.exists():
            link.symlink_to("busybox")

    mount_bin = pathlib.Path(shutil.which("mount") or "/usr/bin/mount")
    kmod_bin = pathlib.Path(shutil.which("kmod") or "/usr/bin/kmod")
    shutil.copy2(mount_bin, rootfs / "bin" / "mount")
    (rootfs / "bin" / "mount").chmod(0o755)
    shutil.copy2(kmod_bin, rootfs / "bin" / "kmod")
    (rootfs / "bin" / "kmod").chmod(0o755)
    (rootfs / "bin" / "insmod").symlink_to("kmod")
    (rootfs / "bin" / "rmmod").symlink_to("kmod")

    shutil.copy2(guest_probe, rootfs / "bin" / "guest_probe")
    (rootfs / "bin" / "guest_probe").chmod(0o755)

    if wmi_ko is not None:
        shutil.copy2(wmi_ko, rootfs / "lib" / "modules" / "wmi.ko")
    shutil.copy2(uwcc_ko, rootfs / "lib" / "modules" / "uwcc_rs.ko")

    rootfs_real = rootfs.resolve()
    for bin_path in (guest_probe, busybox, mount_bin, kmod_bin):
        for src_lib, rel_dst in discover_elf_deps(bin_path):
            if ".." in pathlib.PurePosixPath(rel_dst).parts:
                raise RuntimeError(f"refusing unsafe initramfs dependency path: {rel_dst}")
            dst = (rootfs / rel_dst).resolve()
            if not dst.is_relative_to(rootfs_real):
                raise RuntimeError(f"initramfs dependency escapes rootfs: {rel_dst}")
            if not dst.exists():
                dst.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(src_lib, dst)
                dst.chmod(0o755)

    wmi_init_cmd = (
        'insmod /lib/modules/wmi.ko || { echo "INSMOD_WMI_FAILED"; poweroff -f; }'
        if wmi_ko is not None
        else '[ -d /sys/bus/wmi ] || { echo "WMI_BUS_MISSING"; poweroff -f; }'
    )
    init_script = rootfs / "init"
    init_template = """#!/bin/sh
export PATH=/bin:/sbin:/usr/bin:/usr/sbin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
mkdir -p /dev/pts /tmp

__WMI_INIT_CMD__
insmod /lib/modules/uwcc_rs.ko || { echo "INSMOD_UWCC_FAILED"; poweroff -f; }

/bin/guest_probe
PROBE_RC=$?

rmmod uwcc_rs
RMMOD_RC=$?
DEV_GONE=0
if [ ! -e /dev/uwcc ]; then
    DEV_GONE=1
fi

echo "===UWCC_DRIVER_VM_UNLOAD:rmmod_rc=$RMMOD_RC,dev_gone=$DEV_GONE==="
echo "===UWCC_DRIVER_VM_DMESG_BEGIN==="
dmesg
echo "===UWCC_DRIVER_VM_DMESG_END==="

FINAL_RC=0
if [ "$PROBE_RC" -ne 0 ] || [ "$RMMOD_RC" -ne 0 ] || [ "$DEV_GONE" -ne 1 ]; then
    FINAL_RC=1
fi
echo "===UWCC_DRIVER_VM_INIT_DONE:rc=$FINAL_RC==="
poweroff -f
"""
    init_script.write_text(
        init_template.replace("__WMI_INIT_CMD__", wmi_init_cmd),
        encoding="utf-8",
    )
    init_script.chmod(0o755)

    out_gz = workdir / "initramfs.cpio.gz"
    create_cpio_newc(rootfs, out_gz)
    return out_gz


def extract_between(text: str, begin_marker: str, end_marker: str) -> str:
    b = text.find(begin_marker)
    if b == -1:
        raise RuntimeError(f"missing markers {begin_marker} .. {end_marker} in guest serial output")
    e = text.find(end_marker, b + len(begin_marker))
    if e == -1 or e <= b:
        raise RuntimeError(f"missing markers {begin_marker} .. {end_marker} in guest serial output")
    return text[b + len(begin_marker) : e].strip()


EXPECTED_RESTORE_PHASES = (
    "deadman_c03_timeout",
    "deadman_sigkill_restore",
    "pm_suspend_resume_restore",
)
TOKEN_KV_RE = re.compile(r"\b(tok[1-5])=(\d+)\b")


def verify_causal_vm_restore(
    events: list[dict[str, str]],
    guest_report: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Causally links each verified VM restore phase to independent host EC observer events (A3-RC-004).

    Rejects:
    - clustered restore pairs without intervening manual fan activation;
    - duplicate phase markers in guest_report;
    - out-of-window restore events (when explicit causal windows are supplied);
    - wrong phase or non-monotonic C03 token ordering;
    - absence of physical manual->auto EC state progress.
    """
    tuples = [(e["tag"], e["addr"], e["val"]) for e in events]
    tuple_set = set(tuples)
    for required in (
        ("P", "0000", "0003"),
        ("Q", "0000", "00C3"),
        ("P", "0000", "0000"),
        ("Q", "0000", "00C0"),
        ("B", "0000", "0398"),
        ("D", "0000", "00C8"),
        ("M", "0000", "0002"),
        ("W", "07C6", "0004"),
        ("W", "0751", "0040"),
        ("W", "1804", "0096"),
        ("W", "0751", "00C0"),
        ("W", "0751", "0080"),
        ("W", "0786", "000A"),
        ("W", "0786", "0000"),
    ):
        if required not in tuple_set:
            raise RuntimeError(f"host observer missing expected event {required}; saw {tuples}")

    # Track physical EC state transitions and causal manual->auto restore episodes.
    ec_state: dict[str, int] = {"07C6": 0, "0751": 0}
    restore_pairs = 0
    causal_episodes: list[dict[str, Any]] = []
    manual_entered_idx: int | None = None
    manual_c6_val = 0
    manual_51_val = 0
    episode_legacy_pwm = False
    prev_was_c6_zero = False
    prev_was_c6_zero_from_manual = False

    for idx, (tag, addr, val) in enumerate(tuples):
        if tag == "W":
            ival = int(val, 16)
            was_manual = ((ec_state.get("07C6", 0) & 0x07) != 0) or ((ec_state.get("0751", 0) & 0x40) != 0)
            ec_state[addr] = ival
            now_manual = ((ec_state.get("07C6", 0) & 0x07) != 0) or ((ec_state.get("0751", 0) & 0x40) != 0)
            if not was_manual and now_manual:
                manual_entered_idx = idx
                manual_c6_val = ec_state.get("07C6", 0)
                manual_51_val = ec_state.get("0751", 0)
                episode_legacy_pwm = addr in ("1804", "1809")
            elif now_manual:
                if not (addr == "07C6" and val == "0000"):
                    manual_c6_val |= ec_state.get("07C6", 0)
                manual_51_val = ec_state.get("0751", 0)
                if addr in ("1804", "1809"):
                    episode_legacy_pwm = True

            if addr == "07C6" and val == "0000":
                prev_was_c6_zero = True
                prev_was_c6_zero_from_manual = was_manual
            elif addr == "0751" and (ival & 0x40) == 0 and prev_was_c6_zero:
                restore_pairs += 1
                had_physical_progress = prev_was_c6_zero_from_manual and (manual_entered_idx is not None)
                causal_episodes.append(
                    {
                        "restore_idx": idx,
                        "manual_start_idx": manual_entered_idx,
                        "manual_c6": manual_c6_val,
                        "manual_51": manual_51_val,
                        "restore_51": ival,
                        "legacy_pwm_written": episode_legacy_pwm,
                        "physical_progress": had_physical_progress,
                    }
                )
                manual_entered_idx = None
                manual_c6_val = 0
                manual_51_val = 0
                episode_legacy_pwm = False
                prev_was_c6_zero = False
                prev_was_c6_zero_from_manual = False
            else:
                prev_was_c6_zero = False
                prev_was_c6_zero_from_manual = False
                if not now_manual:
                    manual_entered_idx = None
                    manual_c6_val = 0
                    manual_51_val = 0
                    episode_legacy_pwm = False
        else:
            prev_was_c6_zero = False
            prev_was_c6_zero_from_manual = False
            if ((ec_state.get("07C6", 0) & 0x07) == 0) and ((ec_state.get("0751", 0) & 0x40) == 0):
                manual_entered_idx = None
                manual_c6_val = 0
                manual_51_val = 0

    if restore_pairs < 4 or restore_pairs > 7:
        raise RuntimeError(f"expected 4..=7 auto-fan restore pairs on host observer, observed {restore_pairs}")

    # Every one of the first 3 tested phases MUST demonstrate physical manual->auto progress
    # (rejects clustered pairs and no-op restores over already-auto EC state).
    progress_episodes = [ep for ep in causal_episodes if ep["physical_progress"]]
    if len(progress_episodes) != len(EXPECTED_RESTORE_PHASES):
        raise RuntimeError(
            f"unexpected manual->auto physical progress episode count: observed {len(progress_episodes)}, "
            f"expected exactly {len(EXPECTED_RESTORE_PHASES)}"
        )
    # Reject pre-manual no-op restores (first episode must show real manual->auto progress);
    # a single idempotent release-restore on close(fd1) after Phase 1 re-CLAIM (tok2) is expected
    # on live QEMU hardware (see evidence/artifacts/stand_driver_vm_report.json).
    if not causal_episodes[0]["physical_progress"]:
        raise RuntimeError(
            f"restore episode #1 at event {causal_episodes[0]['restore_idx']} lacked physical manual->auto progress (clustered/no-op restore)"
        )
    # Verify phase-specific manual signatures appear in strict causal order:
    # Phase 1 (timeout): 0x0751=0x40; Phase 2 (SIGKILL): 0x0751=0xC0 (non-boost BIT(7) + boost BIT(6));
    # Phase 3 (PM S3): 0x0751=0x40.
    for idx_ep, ep in enumerate(progress_episodes[:3], start=1):
        if (ep["manual_c6"] & 0x07) != 0x04:
            raise RuntimeError(
                f"causal phase #{idx_ep} missing expected 0x07C6=0x04 manual bit (observed 0x{ep['manual_c6']:02x})"
            )
    expected_51_seq = (0x40, 0xC0, 0x40)
    actual_51_seq = tuple(ep["manual_51"] & 0xC0 for ep in progress_episodes[:3])
    if actual_51_seq != expected_51_seq:
        raise RuntimeError(
            f"causal phase order mismatch on host observer: expected 0x0751 sequence "
            f"{[hex(x) for x in expected_51_seq]}, observed {[hex(x) for x in actual_51_seq]}"
        )
    # Enforce kernel legacy_pwm_active contract: if an episode wrote 0x1804/0x1809,
    # uwcc_ec_restore_fan_auto_locked() clears 0xC0 on 0x0751 (restore_51 & 0xC0 == 0x00).
    for idx_ep, ep in enumerate(progress_episodes[:3], start=1):
        if ep.get("legacy_pwm_written") and (ep["restore_51"] & 0xC0) != 0x00:
            raise RuntimeError(
                f"legacy_pwm_active violation in phase #{idx_ep}: episode wrote 0x1804/0x1809 "
                f"so restore must clear 0xC0 on 0x0751 (observed 0x{ep['restore_51']:02x})"
            )
    # F-14: Phase 2 SIGKILL restore (clean RamFan 1.5 without 0x1804/0x1809) must clear only BIT(6)
    # on 0x0751 and preserve non-boost BIT(7).
    if progress_episodes[1].get("legacy_pwm_written"):
        raise RuntimeError(
            "F-14 violation: Phase 2 SIGKILL episode unexpectedly wrote legacy PWM 0x1804/0x1809"
        )
    if (progress_episodes[1]["restore_51"] & 0xC0) != 0x80:
        raise RuntimeError(
            f"F-14 violation: Phase 2 SIGKILL restore clobbered non-boost 0x0751 bit "
            f"(expected 0x80 after clearing BIT(6), observed 0x{progress_episodes[1]['restore_51']:02x})"
        )

    # F-14 regression verification: non-boost 0x0751=0x80 + TCC 0x0786=0x0A persisted without
    # clobbering 0x0751, followed by teardown (0x0786, 0x00).
    p3_restore_idx = progress_episodes[2]["restore_idx"]
    f14_non_boost_idx = next(
        (i for i in range(p3_restore_idx + 1, len(tuples)) if tuples[i] == ("W", "0751", "0080")),
        None,
    )
    if f14_non_boost_idx is None:
        raise RuntimeError("F-14 violation: missing post-S3 non-boost write ('W', '0751', '0080')")
    f14_tcc_set_idx = next(
        (i for i in range(f14_non_boost_idx + 1, len(tuples)) if tuples[i] == ("W", "0786", "000A")),
        None,
    )
    if f14_tcc_set_idx is None:
        raise RuntimeError("F-14 violation: missing TCC write ('W', '0786', '000A') after non-boost 0x0751")
    f14_tcc_reset_idx = next(
        (i for i in range(f14_tcc_set_idx + 1, len(tuples)) if tuples[i] == ("W", "0786", "0000")),
        None,
    )
    if f14_tcc_reset_idx is None:
        raise RuntimeError("F-14 violation: missing TCC teardown write ('W', '0786', '0000')")
    for i in range(f14_non_boost_idx + 1, f14_tcc_reset_idx):
        t_tag, t_addr, t_val = tuples[i]
        if t_tag == "W" and t_addr == "0751" and (int(t_val, 16) & 0x80) == 0:
            raise RuntimeError(
                f"F-14 violation: non-boost 0x0751 was clobbered to 0x{t_val} at event {i} before TCC teardown"
            )

    # Cross-check guest_report phase uniqueness, order, C03 monotonic tokens, and optional causal windows.
    phase_witnesses: list[dict[str, Any]] = []
    if guest_report is not None:
        if guest_report.get("all_passed") is not True:
            raise RuntimeError("guest_report.all_passed must be True")
        tests = guest_report.get("tests")
        if not isinstance(tests, list):
            raise RuntimeError("guest_report.tests must be a list")
        expected_phase_tokens = {
            "deadman_c03_timeout": ("tok1", "tok2"),
            "deadman_sigkill_restore": ("tok3",),
            "pm_suspend_resume_restore": ("tok4", "tok5"),
        }
        seen_names: set[str] = set()
        phase_positions: dict[str, int] = {}
        tokens: dict[str, int] = {}
        for pos, item in enumerate(tests):
            if not isinstance(item, dict) or not isinstance(item.get("name"), str):
                raise RuntimeError(f"malformed guest_report test entry at index {pos}")
            name = item["name"]
            if name in seen_names:
                raise RuntimeError(f"duplicate phase marker in guest_report: {name!r}")
            seen_names.add(name)
            if name in EXPECTED_RESTORE_PHASES:
                if item.get("passed") is not True:
                    raise RuntimeError(f"restore phase {name!r} failed in guest_report")
                phase_positions[name] = pos
                detail = str(item.get("detail", ""))
                phase_toks: list[str] = []
                for k, v in TOKEN_KV_RE.findall(detail):
                    if k in tokens:
                        raise RuntimeError(f"duplicate C03 token marker {k!r} in guest_report")
                    tokens[k] = int(v)
                    phase_toks.append(k)
                if tuple(phase_toks) != expected_phase_tokens[name]:
                    raise RuntimeError(
                        f"unexpected C03 token keys in phase {name!r}: expected {expected_phase_tokens[name]}, got {tuple(phase_toks)}"
                    )

        # Verify strict phase order in guest_report.
        for req_phase in EXPECTED_RESTORE_PHASES:
            if req_phase not in phase_positions:
                raise RuntimeError(f"missing required restore phase {req_phase!r} in guest_report")
        ordered_pos = [phase_positions[p] for p in EXPECTED_RESTORE_PHASES]
        if ordered_pos != sorted(ordered_pos):
            raise RuntimeError(
                f"wrong restore phase order in guest_report: {phase_positions}"
            )

        # Verify strict monotonic positive C03 token progression 1 <= tok1 < tok2 < tok3 < tok4 < tok5.
        present_tok_keys = [k for k in ("tok1", "tok2", "tok3", "tok4", "tok5") if k in tokens]
        if len(present_tok_keys) < 5:
            raise RuntimeError(
                f"incomplete C03 causal tokens in guest_report (expected tok1..tok5, got {present_tok_keys})"
            )
        tok_vals = [tokens[k] for k in ("tok1", "tok2", "tok3", "tok4", "tok5")]
        if tok_vals[0] < 1 or not all(tok_vals[i] < tok_vals[i + 1] for i in range(len(tok_vals) - 1)):
            raise RuntimeError(f"non-monotonic C03 token sequence in guest_report: {tokens}")

        # Verify optional explicit causal windows (if emitted/supplied).
        windows = guest_report.get("causal_windows")
        if windows is not None:
            if not isinstance(windows, dict):
                raise RuntimeError("guest_report.causal_windows must be a dict")
            prev_hi = -1
            for idx_p, phase_name in enumerate(EXPECTED_RESTORE_PHASES):
                win = windows.get(phase_name)
                if not isinstance(win, dict):
                    raise RuntimeError(f"missing causal window for phase {phase_name!r}")
                lo = win.get("start_event_idx")
                hi = win.get("end_event_idx")
                if (
                    isinstance(lo, bool)
                    or isinstance(hi, bool)
                    or not isinstance(lo, int)
                    or not isinstance(hi, int)
                    or lo < 0
                    or lo > hi
                    or hi >= len(tuples)
                ):
                    raise RuntimeError(f"invalid causal window bounds for {phase_name!r}: {win}")
                r_idx = progress_episodes[idx_p]["restore_idx"]
                if not (lo <= r_idx <= hi):
                    raise RuntimeError(
                        f"out-of-window restore for {phase_name!r}: restore_idx={r_idx} not in [{lo}, {hi}]"
                    )
                if lo <= prev_hi:
                    raise RuntimeError(f"overlapping/non-monotonic causal window for {phase_name!r}: {win}")
                prev_hi = hi

        phase_token_map = {
            "deadman_c03_timeout": tokens["tok1"],
            "deadman_sigkill_restore": tokens["tok3"],
            "pm_suspend_resume_restore": tokens["tok4"],
        }
        for idx_p, phase_name in enumerate(EXPECTED_RESTORE_PHASES):
            ep = progress_episodes[idx_p]
            phase_witnesses.append(
                {
                    "phase": phase_name,
                    "c03_token": phase_token_map[phase_name],
                    "manual_start_idx": ep["manual_start_idx"],
                    "restore_idx": ep["restore_idx"],
                    "physical_progress": True,
                }
            )

    if guest_report is not None:
        f14_entries = [t for t in tests if t.get("name") == "f14_non_boost_and_tcc_no_deadman"]
        if len(f14_entries) != 1 or f14_entries[0].get("passed") is not True:
            raise RuntimeError("F-14 violation: guest_report missing passing f14_non_boost_and_tcc_no_deadman")

    final_c6 = ec_state.get("07C6", -1)
    final_51 = ec_state.get("0751", -1)
    if (final_c6 & 0x07) != 0 or (final_51 & 0x40) != 0:
        raise RuntimeError(
            f"final EC fan state not in auto mode: 0x07C6=0x{final_c6:02x} 0x0751=0x{final_51:02x}"
        )

    return {
        "total_events": len(events),
        "auto_fan_restore_pairs": restore_pairs,
        "physical_progress_episodes": len(progress_episodes),
        "causal_phase_witnesses": phase_witnesses,
        "f14_verified": True,
        "final_ec_07c6": f"0x{final_c6:02x}",
        "final_ec_0751": f"0x{final_51:02x}",
        "events": events,
    }


def parse_and_verify_observer_log(
    obs_path: pathlib.Path,
    guest_report: dict[str, Any] | None = None,
) -> dict[str, Any]:
    fh, _ = _open_regular_file_nonblock(obs_path, label="observer log")
    with fh:
        raw = fh.read(MAX_OBS_LOG_BYTES + 1)
    if len(raw) > MAX_OBS_LOG_BYTES:
        raise RuntimeError(f"observer log exceeds safety bound ({MAX_OBS_LOG_BYTES} bytes)")
    text = raw.decode("utf-8", errors="replace")
    raw_lines = [ln.strip() for ln in text.splitlines() if ln.strip()]
    events: list[dict[str, str]] = []
    for ln in raw_lines:
        m = OBS_LINE_RE.match(ln)
        if not m:
            raise RuntimeError(f"unexpected host observer line on port 0x502: {ln!r}")
        events.append({"tag": m.group(1), "addr": m.group(2), "val": m.group(3)})
    return verify_causal_vm_restore(events, guest_report=guest_report)


def qmp_suspend_wakeup_watcher(
    qmp_sock: pathlib.Path,
    stop_ev: threading.Event,
    qmp_state: dict[str, Any],
    state_lock: threading.Lock,
    connect_timeout_s: float = 30.0,
    wakeup_delay_s: float = 0.5,
) -> None:
    deadline = time.monotonic() + connect_timeout_s
    sock: socket.socket | None = None
    while not stop_ev.is_set() and time.monotonic() < deadline:
        if qmp_sock.exists():
            s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            try:
                s.settimeout(0.5)
                s.connect(str(qmp_sock))
                sock = s
                break
            except OSError:
                s.close()
                time.sleep(0.05)
        else:
            time.sleep(0.05)

    if sock is None:
        if not stop_ev.is_set():
            with state_lock:
                qmp_state["error"] = "timed out waiting for QMP socket"
        return

    try:
        with sock, selectors.DefaultSelector() as sel:
            sock.settimeout(5.0)
            sel.register(sock, selectors.EVENT_READ)
            buf = b""
            greeted = False
            quit_sent = False
            while not stop_ev.is_set():
                with state_lock:
                    req_quit = bool(qmp_state.get("request_quit"))
                if greeted and not quit_sent and req_quit:
                    sock.sendall(b'{"execute":"quit"}\n')
                    quit_sent = True
                if not sel.select(timeout=0.1):
                    continue
                chunk = sock.recv(4096)
                if not chunk:
                    if buf.strip():
                        with state_lock:
                            if qmp_state.get("error") is None:
                                qmp_state["error"] = "QMP stream ended with unterminated trailing frame"
                    break
                buf += chunk
                if len(buf) > MAX_QMP_BUF_BYTES:
                    with state_lock:
                        qmp_state["error"] = f"QMP line buffer exceeded {MAX_QMP_BUF_BYTES} bytes"
                    return
                while b"\n" in buf:
                    raw_line, buf = buf.split(b"\n", 1)
                    line = raw_line.decode("utf-8", errors="replace").strip()
                    if not line:
                        continue
                    if not greeted:
                        greeted = True
                        with state_lock:
                            qmp_state["greeting"] = line
                        try:
                            greeting_msg = json.loads(line)
                        except json.JSONDecodeError as exc:
                            with state_lock:
                                qmp_state["error"] = f"QMP greeting is malformed JSON: {exc}"
                            return
                        if not isinstance(greeting_msg, dict) or "QMP" not in greeting_msg:
                            with state_lock:
                                qmp_state["error"] = "QMP greeting must be a JSON object containing 'QMP'"
                            return
                        sock.sendall(b'{"execute":"qmp_capabilities"}\n')
                        continue
                    with state_lock:
                        msgs = qmp_state.setdefault("messages", [])
                        if len(msgs) < MAX_QMP_MESSAGES:
                            msgs.append(line)
                    try:
                        msg = json.loads(line)
                    except json.JSONDecodeError as exc:
                        with state_lock:
                            qmp_state["error"] = f"QMP returned malformed JSON payload: {exc}"
                        return
                    if not isinstance(msg, dict):
                        with state_lock:
                            qmp_state["error"] = (
                                f"QMP returned non-object JSON payload: {type(msg).__name__}"
                            )
                        return
                    if "error" in msg:
                        with state_lock:
                            qmp_state["error"] = f"QMP returned error response: {msg['error']}"
                        return
                    ev = msg.get("event")
                    if ev == "SUSPEND":
                        with state_lock:
                            qmp_state["suspend_observed"] = True
                        if stop_ev.wait(wakeup_delay_s):
                            break
                        sock.sendall(b'{"execute":"system_wakeup"}\n')
                    elif ev == "WAKEUP":
                        with state_lock:
                            qmp_state["wakeup_observed"] = True
    except OSError as exc:
        with state_lock:
            shutdown_expected = stop_ev.is_set() or bool(qmp_state.get("request_quit"))
        if not shutdown_expected:
            with state_lock:
                qmp_state["error"] = str(exc)


def check_dmesg_and_serial_tail(serial_out: str) -> str:
    begin_marker = "===UWCC_DRIVER_VM_DMESG_BEGIN==="
    end_marker = "===UWCC_DRIVER_VM_DMESG_END==="
    begin_pos = serial_out.find(begin_marker)
    if begin_pos == -1:
        raise RuntimeError(f"missing markers {begin_marker} .. {end_marker} in guest serial output")
    end_pos = serial_out.find(end_marker, begin_pos + len(begin_marker))
    if end_pos == -1 or end_pos <= begin_pos:
        raise RuntimeError(f"missing markers {begin_marker} .. {end_marker} in guest serial output")
    dmesg_text = serial_out[begin_pos + len(begin_marker) : end_pos].strip()
    if DMESG_BAD_RE.search(dmesg_text):
        bad_hits = [pat for pat in DMESG_BAD_PATTERNS if pat in dmesg_text]
        if bad_hits:
            raise RuntimeError(f"kernel dmesg reported unsafe diagnostics {bad_hits}:\n{dmesg_text}")
    tail_text = serial_out[end_pos + len(end_marker) :]
    if DMESG_BAD_RE.search(tail_text):
        tail_hits = [pat for pat in DMESG_BAD_PATTERNS if pat in tail_text]
        if tail_hits:
            raise RuntimeError(
                f"serial tail after {end_marker} reported unsafe diagnostics {tail_hits}:\n{tail_text}"
            )
    return dmesg_text


def parse_guest_report(report_json_text: str) -> dict[str, Any]:
    guest_report = json.loads(report_json_text)
    if not isinstance(guest_report, dict):
        raise RuntimeError(f"guest report root must be a JSON object, got {type(guest_report).__name__}")
    tests = guest_report.get("tests")
    if guest_report.get("all_passed") is not True or not isinstance(tests, list):
        raise RuntimeError(f"guest report malformed or failed: {json.dumps(guest_report, indent=2)}")
    by_name: dict[str, dict[str, Any]] = {}
    for idx, item in enumerate(tests):
        if not isinstance(item, dict):
            raise RuntimeError(f"guest report test entry #{idx} is not an object: {item!r}")
        name = item.get("name")
        if not isinstance(name, str) or not name:
            raise RuntimeError(f"guest report test entry #{idx} missing valid string name: {item!r}")
        if name in by_name:
            raise RuntimeError(f"guest report contains duplicate test name: {name!r}")
        if item.get("passed") is not True:
            raise RuntimeError(f"guest test failed: {name!r}: {json.dumps(item)}")
        by_name[name] = item
    missing_or_failed = [
        name
        for name in EXPECTED_GUEST_TESTS
        if name not in by_name or by_name[name].get("passed") is not True
    ]
    if missing_or_failed:
        raise RuntimeError(
            f"guest tests missing or failed {missing_or_failed}: {json.dumps(guest_report, indent=2)}"
        )
    return guest_report


def run_driver_in_vm(args: argparse.Namespace) -> dict[str, Any]:
    kver = args.kver
    _validate_kver(kver)
    if (
        isinstance(args.timeout, bool)
        or not isinstance(args.timeout, int)
        or args.timeout <= 0
        or args.timeout > MAX_TIMEOUT_SECS
    ):
        raise ValueError(
            f"timeout must be an integer in 1..={MAX_TIMEOUT_SECS}, got {args.timeout!r}"
        )
    kdir_candidates = [
        pathlib.Path(f"/usr/lib/modules/{kver}/build"),
        pathlib.Path(f"/lib/modules/{kver}/build"),
    ]
    kdir = next((p for p in kdir_candidates if p.exists()), kdir_candidates[0])
    vmlinuz_candidates = [
        pathlib.Path(f"/usr/lib/modules/{kver}/vmlinuz"),
        pathlib.Path(f"/boot/vmlinuz-{kver}"),
    ]
    vmlinuz = next((p for p in vmlinuz_candidates if p.exists()), vmlinuz_candidates[0])
    wmi_src: pathlib.Path | None
    try:
        wmi_src = resolve_wmi_module_path(kver)
    except FileNotFoundError:
        if is_wmi_builtin(kver, kdir=kdir):
            wmi_src = None
        else:
            raise
    required_paths = [kdir, vmlinuz, ASL_PATH, PROBE_C_PATH]
    if wmi_src is not None:
        required_paths.append(wmi_src)
    for p in required_paths:
        if not p.exists():
            raise RuntimeError(f"required path missing: {p}")

    qemu_bin, qemu_env, qemu_extra = resolve_qemu(args.qemu)

    ctx_mgr = (
        tempfile.TemporaryDirectory(prefix="uwcc-driver-vm-")
        if not args.keep_workdir
        else None
    )
    workdir = pathlib.Path(ctx_mgr.name if ctx_mgr else tempfile.mkdtemp(prefix="uwcc-driver-vm-"))

    try:
        # 1. Stage kernel/uwcc-rs out of git tree and compile real uwcc_rs.ko
        modbuild = workdir / "modbuild"
        (modbuild / "include" / "uapi").mkdir(parents=True)
        (modbuild / "src").mkdir(parents=True)
        for fname in ("Kbuild", "Makefile", "dkms.conf"):
            shutil.copy2(UWCC_MOD_SRC / fname, modbuild / fname)
        shutil.copy2(UWCC_MOD_SRC / "include" / "uapi" / "uwcc.h", modbuild / "include" / "uapi" / "uwcc.h")
        for f in (UWCC_MOD_SRC / "src").iterdir():
            if f.is_file():
                shutil.copy2(f, modbuild / "src" / f.name)

        subprocess.run(
            ["make", "-j2", f"KVER={kver}", f"KDIR={kdir}", "modules"],
            cwd=modbuild,
            check=True,
            timeout=300,
        )
        uwcc_ko = modbuild / "uwcc_rs.ko"
        uwcc_ko_sha256 = sha256_file(uwcc_ko)

        # 2. Decompress wmi.ko from matching host kernel package (unless CONFIG_ACPI_WMI=y)
        wmi_ko: pathlib.Path | None = None
        if wmi_src is not None:
            wmi_ko = workdir / "wmi.ko"
            wmi_ko.write_bytes(decompress_kernel_module(wmi_src))

        # 3. Compile clean-room ACPI SSDT AML with iasl (wrap table header in workdir)
        asl_copy = workdir / "uwcc_vm_ssdt.asl"
        def_kw = "Definition" + "Block"
        asl_body = ASL_PATH.read_text(encoding="utf-8")
        asl_wrapped = (
            f'{def_kw} ("", "SSDT", 2, "UWCCVM", "INOUVM01", 0x00000001)\n'
            "{\n"
            "    External (\\_SB, DeviceObj)\n"
            f"{asl_body}\n"
            "}\n"
        )
        asl_copy.write_text(asl_wrapped, encoding="utf-8")
        subprocess.run(["iasl", "-p", str(workdir / "uwcc_vm_ssdt"), str(asl_copy)], check=True, timeout=60)
        aml_path = workdir / "uwcc_vm_ssdt.aml"
        ssdt_sha256 = sha256_file(aml_path)

        # 4. Compile guest userspace UAPI test harness
        guest_probe = workdir / "guest_probe"
        subprocess.run(
            [
                "gcc",
                "-O2",
                "-Wall",
                "-Wextra",
                "-Werror",
                f"-I{UWCC_MOD_SRC / 'include' / 'uapi'}",
                "-o",
                str(guest_probe),
                str(PROBE_C_PATH),
            ],
            check=True,
            timeout=60,
        )

        # 5. Build initramfs
        initramfs = build_guest_initramfs(workdir, uwcc_ko, wmi_ko, guest_probe)

        # 6. Boot isolated QEMU VM with zero host passthrough + port 0x502 observer
        obs_log = workdir / "host_ec_observer.log"
        obs_log.write_text("", encoding="utf-8")
        qmp_sock = workdir / "qmp.sock"

        kvm_ok = not getattr(args, "tcg_only", False) and os.access("/dev/kvm", os.R_OK | os.W_OK)
        if ":" in str(aml_path):
            raise ValueError(
                f"QEMU -acpitable file= splits on ':' and cannot accept path: {aml_path}"
            )
        if len(os.fsencode(qmp_sock)) >= 108:
            raise ValueError(
                f"QMP AF_UNIX socket path exceeds 107-byte sun_path limit: {qmp_sock}"
            )
        accel = "kvm" if kvm_ok else "tcg"
        qemu_cmd = [str(qemu_bin), *qemu_extra, "-M", "q35"]
        if kvm_ok:
            qemu_cmd.extend(["-enable-kvm", "-cpu", "host"])
        else:
            qemu_cmd.extend(["-cpu", "max"])
        qemu_cmd.extend(
            [
                "-smp",
                "2",
                "-m",
                "512M",
                "-nographic",
                "-nodefaults",
                "-no-reboot",
                "-kernel",
                str(vmlinuz),
                "-initrd",
                str(initramfs),
                "-append",
                "console=ttyS0,115200 quiet loglevel=4 panic=-1 rdinit=/init",
                "-serial",
                "stdio",
                "-acpitable",
                f"file={_escape_qemu_opt(str(aml_path))}",
                "-chardev",
                f"file,id=ecobs,path={_escape_qemu_opt(str(obs_log))}",
                "-device",
                "isa-debugcon,iobase=0x502,chardev=ecobs",
                "-chardev",
                f"socket,id=qmp0,path={_escape_qemu_opt(str(qmp_sock))},server=on,wait=off",
                "-mon",
                "chardev=qmp0,mode=control",
            ]
        )

        state_lock = threading.Lock()
        qmp_state: dict[str, Any] = {
            "suspend_observed": False,
            "wakeup_observed": False,
            "request_quit": False,
            "error": None,
        }
        qmp_stop = threading.Event()
        qmp_connect_timeout = min(30.0, max(8.0, float(args.timeout) / 2.0))
        qmp_thread = threading.Thread(
            target=qmp_suspend_wakeup_watcher,
            args=(qmp_sock, qmp_stop, qmp_state, state_lock, qmp_connect_timeout),
            daemon=True,
        )
        qmp_started = False
        proc: subprocess.Popen[str] | None = None
        serial_thread: threading.Thread | None = None
        serial_lines: list[str] = []
        serial_bytes = 0
        serial_truncated = False
        saw_init_done = False
        saw_power_down = False
        done_seen_at: float | None = None

        try:
            qmp_thread.start()
            qmp_started = True

            proc = subprocess.Popen(
                qemu_cmd,
                env=qemu_env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                encoding="utf-8",
                errors="replace",
            )

            def _drain_serial() -> None:
                nonlocal serial_bytes, serial_truncated, saw_init_done, saw_power_down, done_seen_at
                assert proc is not None and proc.stdout is not None
                carry = ""
                while True:
                    try:
                        ln = proc.stdout.readline(65536)
                    except ValueError:
                        break
                    if not ln:
                        break
                    window = carry + ln
                    carry = "" if ln.endswith("\n") else window[-64:]
                    if not saw_init_done and "===UWCC_DRIVER_VM_INIT_DONE:" in window:
                        saw_init_done = True
                    if not saw_power_down and "reboot: Power down" in window:
                        saw_power_down = True
                    ln_bytes = 0 if serial_truncated else len(ln.encode("utf-8", errors="replace"))
                    with state_lock:
                        if saw_init_done and saw_power_down and done_seen_at is None:
                            done_seen_at = time.monotonic()
                        if (
                            not serial_truncated
                            and len(serial_lines) < MAX_SERIAL_LINES
                            and serial_bytes + ln_bytes <= MAX_SERIAL_BYTES
                        ):
                            serial_lines.append(ln)
                            serial_bytes += ln_bytes
                        else:
                            serial_truncated = True

            serial_thread = threading.Thread(target=_drain_serial, daemon=True)
            serial_thread.start()
            deadline = time.monotonic() + float(args.timeout)
            while proc.poll() is None:
                now = time.monotonic()
                try:
                    obs_size = obs_log.stat().st_size
                except FileNotFoundError:
                    obs_size = 0
                if obs_size > MAX_OBS_LOG_BYTES:
                    proc.kill()
                    try:
                        proc.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        pass
                    raise RuntimeError(
                        f"observer log exceeded {MAX_OBS_LOG_BYTES}-byte live safety cap"
                    )
                with state_lock:
                    qmp_err = qmp_state["error"]
                    done_ts = done_seen_at
                    is_truncated = serial_truncated
                    if done_ts is not None and (now - done_ts) >= 1.5 and not qmp_state["request_quit"]:
                        qmp_state["request_quit"] = True
                if is_truncated:
                    proc.kill()
                    try:
                        proc.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        pass
                    raise RuntimeError(
                        f"VM serial output exceeded cap ({MAX_SERIAL_LINES} lines / {MAX_SERIAL_BYTES} bytes)"
                    )
                if qmp_err:
                    proc.kill()
                    try:
                        proc.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        pass
                    raise RuntimeError(f"QMP watcher failed during VM run: {qmp_err}")
                if now >= deadline:
                    proc.kill()
                    try:
                        proc.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        pass
                    serial_thread.join(timeout=2.0)
                    qmp_stop.set()
                    qmp_thread.join(timeout=2.0)
                    with state_lock:
                        tail = "\n".join("".join(serial_lines).splitlines()[-80:])
                        qmp_snap = dict(qmp_state)
                    raise RuntimeError(
                        f"QEMU timed out after {args.timeout}s (qmp={qmp_snap}). Tail:\n{tail}"
                    )
                time.sleep(0.1)
        finally:
            if proc is not None and proc.poll() is None:
                proc.kill()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    pass
            if serial_thread is not None and serial_thread.is_alive():
                serial_thread.join(timeout=2.0)
            if (
                proc is not None
                and proc.stdout is not None
                and (serial_thread is None or not serial_thread.is_alive())
            ):
                try:
                    proc.stdout.close()
                except (OSError, ValueError):
                    pass
            qmp_stop.set()
            if qmp_started:
                qmp_thread.join(timeout=2.0)
        with state_lock:
            if serial_truncated:
                raise RuntimeError(
                    f"VM serial output exceeded cap ({MAX_SERIAL_LINES} lines / {MAX_SERIAL_BYTES} bytes)"
                )
            serial_out = "".join(serial_lines)
        if proc.returncode != 0:
            tail = "\n".join(serial_out.splitlines()[-80:])
            raise RuntimeError(f"QEMU exited with code {proc.returncode}. Tail:\n{tail}")

        if "===UWCC_DRIVER_VM_REPORT_BEGIN===" not in serial_out:
            tail = "\n".join(serial_out.splitlines()[-80:])
            raise RuntimeError(f"guest serial output missing report markers. Tail:\n{tail}")

        report_json_text = extract_between(
            serial_out,
            "===UWCC_DRIVER_VM_REPORT_BEGIN===",
            "===UWCC_DRIVER_VM_REPORT_END===",
        )
        guest_report = parse_guest_report(report_json_text)

        if "===UWCC_DRIVER_VM_UNLOAD:rmmod_rc=0,dev_gone=1===" not in serial_out:
            raise RuntimeError("uwcc_rs rmmod or /dev/uwcc removal check failed")
        if "===UWCC_DRIVER_VM_INIT_DONE:rc=0===" not in serial_out:
            raise RuntimeError("guest init did not exit cleanly with rc=0")

        dmesg_text = check_dmesg_and_serial_tail(serial_out)
        if "uwcc_rs: dead-man switch restored automatic EC fan control" not in dmesg_text:
            raise RuntimeError("expected dead-man auto-restore log missing from guest dmesg")
        if getattr(args, "require_debug_kernel", False):
            debug_markers = (
                "kasan: KernelAddressSanitizer initialized",
                "Lock dependency validator:",
            )
            if not any(m in dmesg_text for m in debug_markers):
                raise RuntimeError("debug kernel required (--require-debug-kernel) but KASAN/lockdep markers absent in dmesg")
        if obs_log.stat().st_size > MAX_OBS_LOG_BYTES:
            raise RuntimeError(f"observer log exceeds safety bound ({MAX_OBS_LOG_BYTES} bytes)")

        with state_lock:
            qmp_snap_final = dict(qmp_state)
        if qmp_snap_final.get("error"):
            raise RuntimeError(f"QMP suspend/wakeup watcher failed: {qmp_snap_final['error']}")
        if not qmp_snap_final["suspend_observed"] or not qmp_snap_final["wakeup_observed"]:
            raise RuntimeError(f"QMP ACPI S3 SUSPEND/WAKEUP witness incomplete: {qmp_snap_final}")

        observer_summary = parse_and_verify_observer_log(obs_log, guest_report=guest_report)
        observer_summary["qmp_acpi_s3_suspend_observed"] = True
        observer_summary["qmp_acpi_s3_wakeup_observed"] = True

        revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=REPO_ROOT, text=True, timeout=15).strip()
        summary: dict[str, Any] = {
            "schema_version": 1,
            "requirement_id": "STAND.DRIVER",
            "isolation_layer": "L4:Driver-in-VM",
            "host_device_passthrough": False,
            "git_revision": revision,
            "guest_kernel_release": kver,
            "qemu_version": subprocess.check_output([str(qemu_bin), "--version"], env=qemu_env, text=True, timeout=15)
            .splitlines()[0]
            .strip(),
            "qemu_accel": accel,
            "uwcc_rs_ko_sha256": uwcc_ko_sha256,
            "ssdt_aml_sha256": ssdt_sha256,
            "unload_verified": True,
            "dmesg_clean": True,
            "guest_report": guest_report,
            "independent_host_observer": observer_summary,
        }
        return summary
    finally:
        if ctx_mgr is not None:
            ctx_mgr.cleanup()


def _assert_no_symlink_components(path: pathlib.Path) -> None:
    for candidate in (path, pathlib.Path(os.path.abspath(str(path)))):
        cur = pathlib.Path()
        for part in candidate.parts:
            cur = cur / part
            if cur.is_symlink():
                raise RuntimeError(f"refusing to write report through symlink path component: {cur}")


def _open_parent_dir_nofollow(parent: pathlib.Path, *, create_missing: bool = True) -> int:
    abs_parent = pathlib.Path(os.path.abspath(str(parent)))
    parts = abs_parent.parts
    if not parts:
        raise RuntimeError(f"invalid parent directory: {parent}")
    dir_flags = os.O_RDONLY
    if hasattr(os, "O_DIRECTORY"):
        dir_flags |= os.O_DIRECTORY
    if hasattr(os, "O_NOFOLLOW"):
        dir_flags |= os.O_NOFOLLOW
    cur_fd = os.open(parts[0], dir_flags)
    try:
        for part in parts[1:]:
            if not part or part == ".":
                continue
            try:
                try:
                    next_fd = os.open(part, dir_flags, dir_fd=cur_fd)
                except FileNotFoundError:
                    if not create_missing:
                        raise
                    try:
                        os.mkdir(part, 0o755, dir_fd=cur_fd)
                    except FileExistsError:
                        pass
                    next_fd = os.open(part, dir_flags, dir_fd=cur_fd)
            except OSError as exc:
                if exc.errno in (errno.ELOOP, errno.ENOTDIR):
                    raise RuntimeError(
                        f"refusing to traverse symlink path component: {part}"
                    ) from exc
                raise
            old_fd = cur_fd
            cur_fd = next_fd
            os.close(old_fd)
        return cur_fd
    except BaseException:
        os.close(cur_fd)
        raise


def _write_report_atomic(out_path: pathlib.Path, text: str) -> None:
    _assert_no_symlink_components(out_path)
    if not out_path.name or out_path.name in (".", ".."):
        raise RuntimeError(f"invalid report filename: {out_path}")
    parent_fd = _open_parent_dir_nofollow(out_path.parent)
    try:
        try:
            st = os.lstat(out_path.name, dir_fd=parent_fd)
            if stat.S_ISLNK(st.st_mode):
                raise RuntimeError(f"refusing to overwrite symlink report path: {out_path}")
        except FileNotFoundError:
            pass
        flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL
        if hasattr(os, "O_NOFOLLOW"):
            flags |= os.O_NOFOLLOW
        tmp_name = None
        fd = -1
        for _ in range(32):
            candidate = f".{out_path.name}.tmp.{os.getpid()}.{secrets.token_hex(8)}"
            try:
                fd = os.open(candidate, flags, 0o600, dir_fd=parent_fd)
                tmp_name = candidate
                break
            except FileExistsError:
                continue
        if tmp_name is None or fd < 0:
            raise RuntimeError("exhausted temporary report filename attempts")
        fd_owned = False
        try:
            fh = os.fdopen(fd, "w", encoding="utf-8")
            fd_owned = True
            with fh:
                fh.write(text)
                fh.flush()
                os.fsync(fh.fileno())
            os.replace(tmp_name, out_path.name, src_dir_fd=parent_fd, dst_dir_fd=parent_fd)
        except BaseException:
            if not fd_owned:
                try:
                    os.close(fd)
                except OSError:
                    pass
            try:
                os.unlink(tmp_name, dir_fd=parent_fd)
            except OSError:
                pass
            raise
    finally:
        os.close(parent_fd)


def resolve_wmi_module_path(
    kver: str,
    module_roots: tuple[pathlib.Path, ...] | None = None,
) -> pathlib.Path:
    """Resolve host wmi.ko(.zst|.xz|.gz|) across Arch (platform/wmi) and Ubuntu/LTS (platform/x86)."""
    if module_roots is None:
        _validate_kver(kver)
    roots = (
        module_roots
        if module_roots is not None
        else (
            pathlib.Path(f"/usr/lib/modules/{kver}"),
            pathlib.Path(f"/lib/modules/{kver}"),
        )
    )
    def _contained_file(path: pathlib.Path, root_real: pathlib.Path) -> bool:
        try:
            return not path.is_symlink() and path.is_file() and path.resolve().is_relative_to(root_real)
        except OSError:
            return False

    resolved_roots: list[pathlib.Path] = []
    seen_roots: set[pathlib.Path] = set()
    for root in roots:
        try:
            root_real = root.resolve()
        except OSError:
            continue
        if root_real in seen_roots:
            continue
        seen_roots.add(root_real)
        resolved_roots.append(root_real)

    # 1. Prefer modules.dep when present so custom/distro layouts resolve accurately.
    for root_real in resolved_roots:
        dep_file = root_real / "modules.dep"
        if _contained_file(dep_file, root_real):
            try:
                dep_raw = _read_file_bytes_bounded(
                    dep_file, MAX_MODULES_DEP_BYTES, label="modules.dep", nofollow=True
                )
                for line in dep_raw.decode("utf-8", errors="ignore").splitlines():
                    mod_rel = line.split(":", 1)[0].strip()
                    mod_posix = pathlib.PurePosixPath(mod_rel)
                    if not mod_rel or "\x00" in mod_rel or mod_posix.is_absolute() or ".." in mod_posix.parts:
                        continue
                    name = mod_posix.name
                    if name in ("wmi.ko", "wmi.ko.zst", "wmi.ko.xz", "wmi.ko.gz"):
                        cand = root_real / mod_rel
                        if _contained_file(cand, root_real):
                            return cand.resolve()
            except OSError:
                pass
    # 2. Fallback to well-known platform/wmi and platform/x86 paths with all compression suffixes.
    candidates: list[tuple[pathlib.Path, pathlib.Path]] = []
    for subdir in ("kernel/drivers/platform/wmi", "kernel/drivers/platform/x86"):
        for suffix in (".zst", ".xz", ".gz", ""):
            for root_real in resolved_roots:
                candidates.append((root_real / subdir / f"wmi.ko{suffix}", root_real))
    if not candidates:
        raise FileNotFoundError(f"no module roots provided for kernel {kver}")
    for p, root_real in candidates:
        if _contained_file(p, root_real):
            return p.resolve()
    raise FileNotFoundError(f"contained wmi kernel module not found for kernel {kver}")


def is_wmi_builtin(
    kver: str,
    module_roots: tuple[pathlib.Path, ...] | None = None,
    kdir: pathlib.Path | None = None,
) -> bool:
    """Return True when ACPI WMI is built into the kernel (CONFIG_ACPI_WMI=y)."""
    if module_roots is None:
        _validate_kver(kver)
    roots = (
        module_roots
        if module_roots is not None
        else (
            pathlib.Path(f"/usr/lib/modules/{kver}"),
            pathlib.Path(f"/lib/modules/{kver}"),
        )
    )
    seen_roots: set[pathlib.Path] = set()
    for root in roots:
        try:
            root_real = root.resolve()
        except OSError:
            continue
        if root_real in seen_roots:
            continue
        seen_roots.add(root_real)
        builtin_file = root_real / "modules.builtin"
        try:
            if (
                not builtin_file.is_symlink()
                and builtin_file.is_file()
                and builtin_file.resolve().is_relative_to(root_real)
            ):
                raw = _read_file_bytes_bounded(
                    builtin_file, MAX_MODULES_DEP_BYTES, label="modules.builtin", nofollow=True
                )
                for line in raw.decode("utf-8", errors="ignore").splitlines():
                    entry = line.strip()
                    if entry == "wmi.ko" or entry.endswith("/wmi.ko"):
                        return True
        except OSError:
            pass

    cfg_dirs: list[pathlib.Path] = []
    if kdir is not None:
        cfg_dirs.append(kdir)
    for root in roots:
        cfg_dirs.append(root / "build")
    seen_cfg_dirs: set[pathlib.Path] = set()
    for cfg_dir in cfg_dirs:
        try:
            cfg_real = cfg_dir.resolve()
        except OSError:
            continue
        if cfg_real in seen_cfg_dirs:
            continue
        seen_cfg_dirs.add(cfg_real)
        for rel in (".config", "include/config/auto.conf"):
            cfg_path = cfg_real / rel
            if not cfg_path.is_file():
                continue
            try:
                raw = _read_file_bytes_bounded(
                    cfg_path, MAX_MODULES_DEP_BYTES, label=rel, nofollow=False
                )
                for line in raw.decode("utf-8", errors="ignore").splitlines():
                    if line.strip() == "CONFIG_ACPI_WMI=y":
                        return True
            except OSError:
                pass
    return False


MAX_MODULES_DEP_BYTES = 16 * 1024 * 1024
MAX_KERNEL_MODULE_BYTES = 32 * 1024 * 1024


def _read_file_bytes_bounded(
    path: pathlib.Path, max_bytes: int, *, label: str, nofollow: bool = False
) -> bytes:
    fh, st = _open_regular_file_nonblock(path, label=label, nofollow=nofollow)
    with fh:
        if st.st_size > max_bytes:
            raise RuntimeError(f"{label} {path} exceeds {max_bytes}-byte safety bound")
        data = fh.read(max_bytes + 1)
    if len(data) > max_bytes:
        raise RuntimeError(f"{label} {path} exceeds {max_bytes}-byte safety bound")
    return data


def _decompress_cmd_bounded(
    cmd: list[str],
    mod_path: pathlib.Path,
    *,
    input_bytes: bytes | None = None,
    max_bytes: int | None = None,
    timeout_s: float = 60.0,
) -> bytes:
    in_view = memoryview(input_bytes) if input_bytes is not None else None
    in_off = 0
    stdout_chunks: list[bytes] = []
    stdout_len = 0
    stderr_chunks: list[bytes] = []
    stderr_kept = 0
    max_stderr_keep = 64 * 1024
    limit = MAX_KERNEL_MODULE_BYTES if max_bytes is None else max_bytes
    deadline = time.monotonic() + timeout_s
    sel = selectors.DefaultSelector()
    try:
        proc = subprocess.Popen(
            cmd,
            stdin=subprocess.PIPE if input_bytes is not None else subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
    except BaseException:
        sel.close()
        raise
    assert proc.stdout is not None and proc.stderr is not None
    try:
        os.set_blocking(proc.stdout.fileno(), False)
        os.set_blocking(proc.stderr.fileno(), False)
        sel.register(proc.stdout, selectors.EVENT_READ, "stdout")
        sel.register(proc.stderr, selectors.EVENT_READ, "stderr")
        if proc.stdin is not None:
            if in_view is not None and len(in_view) > 0:
                os.set_blocking(proc.stdin.fileno(), False)
                sel.register(proc.stdin, selectors.EVENT_WRITE, "stdin")
            else:
                proc.stdin.close()

        while sel.get_map():
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise subprocess.TimeoutExpired(cmd, timeout_s)
            events = sel.select(timeout=min(remaining, 0.25))
            for key, _ in events:
                tag = key.data
                if tag == "stdin":
                    assert proc.stdin is not None and in_view is not None
                    try:
                        written = os.write(proc.stdin.fileno(), in_view[in_off : in_off + 65536])
                        in_off += written
                        if in_off >= len(in_view):
                            sel.unregister(proc.stdin)
                            proc.stdin.close()
                    except BlockingIOError:
                        pass
                    except BrokenPipeError:
                        sel.unregister(proc.stdin)
                        try:
                            proc.stdin.close()
                        except OSError:
                            pass
                elif tag == "stdout":
                    try:
                        chunk = os.read(proc.stdout.fileno(), 65536)
                    except BlockingIOError:
                        continue
                    if not chunk:
                        sel.unregister(proc.stdout)
                        continue
                    stdout_len += len(chunk)
                    if stdout_len > limit:
                        raise RuntimeError(
                            f"decompressed kernel module {mod_path} exceeds {limit}-byte safety bound"
                        )
                    stdout_chunks.append(chunk)
                elif tag == "stderr":
                    try:
                        chunk = os.read(proc.stderr.fileno(), 65536)
                    except BlockingIOError:
                        continue
                    if not chunk:
                        sel.unregister(proc.stderr)
                        continue
                    if stderr_kept < max_stderr_keep:
                        take = chunk[: max_stderr_keep - stderr_kept]
                        stderr_chunks.append(take)
                        stderr_kept += len(take)

        wait_rem = max(0.05, deadline - time.monotonic())
        rc = proc.wait(timeout=wait_rem)
        data = b"".join(stdout_chunks)
        stderr = b"".join(stderr_chunks)
        if rc != 0:
            raise subprocess.CalledProcessError(rc, cmd, output=data, stderr=stderr)
        return data
    except BaseException:
        if proc.poll() is None:
            proc.kill()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                pass
        raise
    finally:
        sel.close()
        for pipe in (proc.stdin, proc.stdout, proc.stderr):
            if pipe is not None:
                try:
                    pipe.close()
                except OSError:
                    pass


def decompress_kernel_module(mod_path: pathlib.Path) -> bytes:
    """Read and decompress a kernel module (.zst, .xz, .gz, or raw .ko) with size bounds."""
    # Read compressed/raw input once with O_NONBLOCK + S_ISREG + size bound to avoid TOCTOU.
    raw = _read_file_bytes_bounded(
        mod_path, MAX_KERNEL_MODULE_BYTES, label="kernel module", nofollow=True
    )
    if mod_path.suffix == ".zst":
        return _decompress_cmd_bounded(["zstd", "-dc"], mod_path, input_bytes=raw)
    if mod_path.suffix == ".xz":
        return _decompress_cmd_bounded(
            ["xz", "-dc", "--memlimit=256MiB"], mod_path, input_bytes=raw
        )
    if mod_path.suffix == ".gz":
        with gzip.GzipFile(fileobj=io.BytesIO(raw), mode="rb") as gz_fh:
            data = gz_fh.read(MAX_KERNEL_MODULE_BYTES + 1)
        if len(data) > MAX_KERNEL_MODULE_BYTES:
            raise RuntimeError(
                f"decompressed kernel module {mod_path} exceeds {MAX_KERNEL_MODULE_BYTES}-byte safety bound"
            )
        return data
    return raw


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--kver", default=os.uname().release, help="Guest kernel release matching /usr/lib/modules/<kver>")
    parser.add_argument("--tcg-only", action="store_true", help="Use QEMU software emulation without probing KVM")
    parser.add_argument("--qemu", default=None, help="Explicit path to qemu-system-x86_64")
    parser.add_argument("--timeout", type=int, default=90, help="QEMU timeout in seconds")
    parser.add_argument("--report-out", type=pathlib.Path, default=None, help="Path to write deterministic JSON report")
    parser.add_argument("--keep-workdir", action="store_true", help="Keep temporary VM build directory for debugging")
    parser.add_argument("--require-debug-kernel", action="store_true", help="Fail if guest dmesg does not show KASAN/lockdep debug kernel markers")
    args = parser.parse_args()
    if args.timeout <= 0 or args.timeout > MAX_TIMEOUT_SECS:
        parser.error(f"--timeout must be between 1 and {MAX_TIMEOUT_SECS} seconds")

    try:
        summary = run_driver_in_vm(args)
        text = json.dumps(summary, indent=2) + "\n"
        if args.report_out is not None:
            _write_report_atomic(args.report_out, text)
    except Exception as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1
    print(
        f"PASS STAND.DRIVER: {len(summary['guest_report']['tests'])} guest suites, "
        f"{summary['independent_host_observer']['auto_fan_restore_pairs']} independent EC auto-restore pairs, "
        f"accel={summary['qemu_accel']}, kernel={summary['guest_kernel_release']}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
