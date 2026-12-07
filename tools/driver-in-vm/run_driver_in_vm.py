#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Reproducible clean-room Driver-in-VM runner for uwcc-rs (STAND.DRIVER / ADR-16)."""

from __future__ import annotations

import argparse
import gzip
import hashlib
import json
import os
import pathlib
import re
import select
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
    "pm_suspend_resume_restore",
)
KVER_RE = re.compile(r"^[A-Za-z0-9._+-]+$")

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
MAX_QMP_BUF_BYTES = 1024 * 1024
MAX_QMP_MESSAGES = 1000


def sha256_file(path: pathlib.Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while chunk := f.read(65536):
            h.update(chunk)
    return h.hexdigest()


def resolve_qemu(explicit: str | None) -> tuple[pathlib.Path, dict[str, str], list[str]]:
    env = os.environ.copy()
    candidates: list[pathlib.Path] = []
    if explicit:
        candidates.append(pathlib.Path(explicit))
    env_q = os.environ.get("QEMU_BIN")
    if env_q:
        candidates.append(pathlib.Path(env_q))
    on_path = shutil.which("qemu-system-x86_64")
    if on_path:
        candidates.append(pathlib.Path(on_path))

    for cand in candidates:
        if cand.is_file() and os.access(cand, os.X_OK):
            extra_args: list[str] = []
            # If using bundled non-system host-tools QEMU, point LD_LIBRARY_PATH and -L to sibling dirs.
            prefix = cand.parent.parent
            lib_dir = prefix / "lib"
            qemu_lib_dir = lib_dir / "qemu"
            share_qemu = prefix / "share" / "qemu"
            if str(prefix) != "/usr" and lib_dir.is_dir():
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
    res = subprocess.run(["ldd", str(binary)], capture_output=True, text=True, timeout=15)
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
            lhs_part = lhs.strip().split()[0]
            rhs_part = rhs.strip().split()[0]
            if lhs_part.startswith("/"):
                paths_to_add.append(lhs_part)
            if rhs_part.startswith("/"):
                paths_to_add.append(rhs_part)
        else:
            paths_to_add.append(line.split()[0])
        for path_part in paths_to_add:
            p = pathlib.Path(path_part)
            if not p.is_absolute() or not p.exists():
                continue
            guest_path = path_part.lstrip("/")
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
        with gzip.GzipFile(filename="", mode="wb", fileobj=raw_f, mtime=0) as gz:
            gz.write(cpio_bytes)


def build_guest_initramfs(
    workdir: pathlib.Path,
    uwcc_ko: pathlib.Path,
    wmi_ko: pathlib.Path,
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

    shutil.copy2(wmi_ko, rootfs / "lib" / "modules" / "wmi.ko")
    shutil.copy2(uwcc_ko, rootfs / "lib" / "modules" / "uwcc_rs.ko")

    for bin_path in (guest_probe, busybox, mount_bin, kmod_bin):
        for src_lib, rel_dst in discover_elf_deps(bin_path):
            dst = rootfs / rel_dst
            if not dst.exists():
                dst.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(src_lib, dst)
                dst.chmod(0o755)

    init_script = rootfs / "init"
    init_script.write_text(
        """#!/bin/sh
export PATH=/bin:/sbin:/usr/bin:/usr/sbin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
mkdir -p /dev/pts /tmp

insmod /lib/modules/wmi.ko || { echo "INSMOD_WMI_FAILED"; poweroff -f; }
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
""",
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


def parse_and_verify_observer_log(obs_path: pathlib.Path) -> dict[str, Any]:
    raw_lines = [ln.strip() for ln in obs_path.read_text(encoding="utf-8", errors="replace").splitlines() if ln.strip()]
    events: list[dict[str, str]] = []
    for ln in raw_lines:
        m = OBS_LINE_RE.match(ln)
        if not m:
            raise RuntimeError(f"unexpected host observer line on port 0x502: {ln!r}")
        events.append({"tag": m.group(1), "addr": m.group(2), "val": m.group(3)})

    tuples = [(e["tag"], e["addr"], e["val"]) for e in events]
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
        ("W", "0751", "0080"),
        ("W", "1804", "00A0"),
    ):
        if required not in tuples:
            raise RuntimeError(f"host observer missing expected event {required}; saw {tuples}")

    # Count distinct autonomous auto-fan restore sequences emitted by uwcc-rs:
    # uwcc_ec_restore_fan_auto_locked writes 0x07C6 <- 0x00 followed by 0x0751 <- 0x00.
    restore_pairs = 0
    ec_state: dict[str, int] = {}
    prev_was_c6_zero = False
    for tag, addr, val in tuples:
        if tag == "W":
            ec_state[addr] = int(val, 16)
            if addr == "07C6" and val == "0000":
                prev_was_c6_zero = True
            elif addr == "0751" and val == "0000" and prev_was_c6_zero:
                restore_pairs += 1
                prev_was_c6_zero = False
            else:
                prev_was_c6_zero = False
        else:
            prev_was_c6_zero = False

    if restore_pairs < 4:
        raise RuntimeError(f"expected >= 4 auto-fan restore pairs on host observer, observed {restore_pairs}")

    final_c6 = ec_state.get("07C6", -1)
    final_51 = ec_state.get("0751", -1)
    if (final_c6 & 0x07) != 0 or (final_51 & 0xF0) != 0:
        raise RuntimeError(
            f"final EC fan state not in auto mode: 0x07C6=0x{final_c6:02x} 0x0751=0x{final_51:02x}"
        )

    return {
        "total_events": len(events),
        "auto_fan_restore_pairs": restore_pairs,
        "final_ec_07c6": f"0x{final_c6:02x}",
        "final_ec_0751": f"0x{final_51:02x}",
        "events": events,
    }


def qmp_suspend_wakeup_watcher(
    qmp_sock: pathlib.Path,
    stop_ev: threading.Event,
    qmp_state: dict[str, Any],
    state_lock: threading.Lock,
    connect_timeout_s: float = 30.0,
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
        with state_lock:
            qmp_state["error"] = "timed out waiting for QMP socket"
        return

    try:
        with sock:
            sock.settimeout(5.0)
            buf = b""
            greeted = False
            quit_sent = False
            while not stop_ev.is_set():
                with state_lock:
                    req_quit = bool(qmp_state.get("request_quit"))
                if greeted and not quit_sent and req_quit:
                    sock.sendall(b'{"execute":"quit"}\n')
                    quit_sent = True
                rdy, _, _ = select.select([sock], [], [], 0.1)
                if not rdy:
                    continue
                chunk = sock.recv(4096)
                if not chunk:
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
                        sock.sendall(b'{"execute":"qmp_capabilities"}\n')
                        continue
                    with state_lock:
                        msgs = qmp_state.setdefault("messages", [])
                        if len(msgs) < MAX_QMP_MESSAGES:
                            msgs.append(line)
                    try:
                        msg = json.loads(line)
                    except json.JSONDecodeError:
                        continue
                    ev = msg.get("event")
                    if ev == "SUSPEND":
                        with state_lock:
                            qmp_state["suspend_observed"] = True
                        if stop_ev.wait(0.5):
                            break
                        sock.sendall(b'{"execute":"system_wakeup"}\n')
                    elif ev == "WAKEUP":
                        with state_lock:
                            qmp_state["wakeup_observed"] = True
    except OSError as exc:
        if not stop_ev.is_set():
            with state_lock:
                qmp_state["error"] = str(exc)


def run_driver_in_vm(args: argparse.Namespace) -> dict[str, Any]:
    kver = args.kver
    if not KVER_RE.fullmatch(kver) or ".." in kver:
        raise ValueError(f"invalid kernel version string: {kver!r}")
    kdir = pathlib.Path(f"/usr/lib/modules/{kver}/build")
    vmlinuz = pathlib.Path(f"/usr/lib/modules/{kver}/vmlinuz")
    wmi_zst = pathlib.Path(f"/usr/lib/modules/{kver}/kernel/drivers/platform/wmi/wmi.ko.zst")
    for p in (kdir, vmlinuz, wmi_zst, ASL_PATH, PROBE_C_PATH):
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

        # 2. Decompress wmi.ko from matching host kernel package
        wmi_ko = workdir / "wmi.ko"
        wmi_bytes = subprocess.check_output(["zstd", "-dc", str(wmi_zst)], timeout=60)
        wmi_ko.write_bytes(wmi_bytes)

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

        kvm_ok = os.access("/dev/kvm", os.R_OK | os.W_OK)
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
                f"file={aml_path}",
                "-chardev",
                f"file,id=ecobs,path={obs_log}",
                "-device",
                "isa-debugcon,iobase=0x502,chardev=ecobs",
                "-qmp",
                f"unix:{qmp_sock},server=on,wait=off",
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
        qmp_thread.start()

        proc = subprocess.Popen(
            qemu_cmd,
            env=qemu_env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            errors="replace",
        )
        serial_lines: list[str] = []
        serial_bytes = 0
        serial_truncated = False
        saw_init_done = False
        saw_power_down = False
        done_seen_at: float | None = None

        def _drain_serial() -> None:
            nonlocal serial_bytes, serial_truncated, saw_init_done, saw_power_down, done_seen_at
            assert proc.stdout is not None
            while True:
                ln = proc.stdout.readline(65536)
                if not ln:
                    break
                with state_lock:
                    if "===UWCC_DRIVER_VM_INIT_DONE:" in ln:
                        saw_init_done = True
                    if "reboot: Power down" in ln:
                        saw_power_down = True
                    if saw_init_done and saw_power_down and done_seen_at is None:
                        done_seen_at = time.monotonic()
                    ln_bytes = len(ln.encode("utf-8", errors="replace"))
                    if len(serial_lines) < MAX_SERIAL_LINES and serial_bytes + ln_bytes <= MAX_SERIAL_BYTES:
                        serial_lines.append(ln)
                        serial_bytes += ln_bytes
                    else:
                        serial_truncated = True

        serial_thread = threading.Thread(target=_drain_serial, daemon=True)
        serial_thread.start()

        try:
            deadline = time.monotonic() + float(args.timeout)
            while proc.poll() is None:
                now = time.monotonic()
                if obs_log.exists() and obs_log.stat().st_size > MAX_OBS_LOG_BYTES:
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
            if proc.poll() is None:
                proc.kill()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    pass
            serial_thread.join(timeout=2.0)
            qmp_stop.set()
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
        guest_report = json.loads(report_json_text)
        tests = guest_report.get("tests")
        if guest_report.get("all_passed") is not True or not isinstance(tests, list):
            raise RuntimeError(f"guest report malformed or failed: {json.dumps(guest_report, indent=2)}")
        by_name = {
            t.get("name"): t
            for t in tests
            if isinstance(t, dict) and isinstance(t.get("name"), str)
        }
        missing_or_failed = [
            name
            for name in EXPECTED_GUEST_TESTS
            if name not in by_name or by_name[name].get("passed") is not True
        ]
        if missing_or_failed:
            raise RuntimeError(
                f"guest tests missing or failed {missing_or_failed}: {json.dumps(guest_report, indent=2)}"
            )

        if "===UWCC_DRIVER_VM_UNLOAD:rmmod_rc=0,dev_gone=1===" not in serial_out:
            raise RuntimeError("uwcc_rs rmmod or /dev/uwcc removal check failed")
        if "===UWCC_DRIVER_VM_INIT_DONE:rc=0===" not in serial_out:
            raise RuntimeError("guest init did not exit cleanly with rc=0")

        dmesg_text = extract_between(
            serial_out,
            "===UWCC_DRIVER_VM_DMESG_BEGIN===",
            "===UWCC_DRIVER_VM_DMESG_END===",
        )
        bad_hits = [pat for pat in DMESG_BAD_PATTERNS if pat in dmesg_text]
        if bad_hits:
            raise RuntimeError(f"kernel dmesg reported unsafe diagnostics {bad_hits}:\n{dmesg_text}")
        if "uwcc_rs: dead-man switch restored automatic EC fan control" not in dmesg_text:
            raise RuntimeError("expected dead-man auto-restore log missing from guest dmesg")
        if getattr(args, "require_debug_kernel", False):
            debug_markers = ("KASAN:", "Lock dependency validator:", "PROVE_LOCKING")
            if not any(m in dmesg_text for m in debug_markers):
                raise RuntimeError("debug kernel required (--require-debug-kernel) but KASAN/lockdep markers absent in dmesg")
        if obs_log.stat().st_size > MAX_OBS_LOG_BYTES:
            raise RuntimeError(f"observer log exceeds safety bound ({MAX_OBS_LOG_BYTES} bytes)")

        with state_lock:
            qmp_snap_final = dict(qmp_state)
        if not qmp_snap_final["suspend_observed"] or not qmp_snap_final["wakeup_observed"]:
            raise RuntimeError(f"QMP ACPI S3 SUSPEND/WAKEUP witness incomplete: {qmp_snap_final}")

        observer_summary = parse_and_verify_observer_log(obs_log)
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


def _write_report_atomic(out_path: pathlib.Path, text: str) -> None:
    cur = pathlib.Path()
    for part in out_path.parts:
        cur = cur / part
        if cur.is_symlink():
            raise RuntimeError(f"refusing to write report through symlink path component: {cur}")
    out_path.parent.mkdir(parents=True, exist_ok=True)
    if out_path.is_symlink():
        raise RuntimeError(f"refusing to overwrite symlink report path: {out_path}")
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL
    if hasattr(os, "O_NOFOLLOW"):
        flags |= os.O_NOFOLLOW
    tmp_path = None
    fd = -1
    for seq in range(32):
        candidate = out_path.parent / f".{out_path.name}.tmp.{os.getpid()}.{seq}"
        try:
            fd = os.open(candidate, flags, 0o600)
            tmp_path = candidate
            break
        except FileExistsError:
            continue
    if tmp_path is None or fd < 0:
        raise RuntimeError("exhausted temporary report filename attempts")
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(text)
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(tmp_path, out_path)
    except Exception:
        try:
            tmp_path.unlink(missing_ok=True)
        except OSError:
            pass
        raise


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--kver", default=os.uname().release, help="Guest kernel release matching /usr/lib/modules/<kver>")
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
