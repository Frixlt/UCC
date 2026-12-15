"""B1 Linux protocol smoke test. Run with the path to ucc-ui. No real display or system bus."""
# SPDX-License-Identifier: GPL-3.0-or-later
import array
import os
import select
import socket
import struct
import subprocess
import sys
import time


def words(*args):
    return struct.pack(f"={len(args)}I", *args)


def string(name):
    data = name.encode() + b"\0"
    return words(len(data)) + data + bytes(-len(data) % 4)


def exercise(binary, desktop, extension, alpha):
    # A minimal in-process Wayland peer. Inspect the actual FD sent by wl_shm.
    sock, client = socket.socketpair()
    sock.settimeout(4)
    env = dict(os.environ, XDG_CURRENT_DESKTOP=desktop, WAYLAND_SOCKET=str(client.fileno()),
               WAYLAND_DISPLAY="ucc-mock", DISPLAY="",
               DBUS_SYSTEM_BUS_ADDRESS="unix:path=/nonexistent/ucc-b1-mock")
    proc = subprocess.Popen([binary, "--mock-window"], pass_fds=(client.fileno(),), env=env)
    client.close()
    objects = {1: "wl_display"}
    globals_ = {"wl_compositor": 4, "wl_shm": 1, "xdg_wm_base": 6, "wl_seat": 5}
    if extension:
        globals_[extension] = 1
    pending = bytearray()
    fds = []
    buffers = {}
    regions = {}
    top = shell = surface = pointer = frame = buffer = opaque = None
    requested = False
    configured = False
    serial = 0

    def packet(obj, opcode, data):
        return words(obj, ((8 + len(data)) << 16) | opcode) + data

    def send(obj, opcode, data=b''):
        sock.sendall(packet(obj, opcode, data))

    def configure(suspended):
        nonlocal serial
        serial += 1
        states = words(4, 9) if suspended else words(0)
        send(top, 0, words(1200, 780) + states)
        send(shell, 0, words(serial))

    def click(x, y):
        batch = packet(pointer, 0, words(10, surface, x * 256, y * 256))
        for state in (1, 0):
            batch += packet(pointer, 3, words(12 - state, 0, 0x110, state))
        sock.sendall(batch)

    def message():
        while len(pending) < 8 or len(pending) < struct.unpack_from("=H", pending, 6)[0]:
            data, anc, _, _ = sock.recvmsg(65536, 1024)
            assert data, f"client closed, status={proc.poll()}"
            pending.extend(data)
            for level, kind, value in anc:
                if level == socket.SOL_SOCKET and kind == socket.SCM_RIGHTS:
                    fd = array.array("i")
                    fd.frombytes(value)
                    fds.extend(fd)
        obj, op, size = struct.unpack_from("=IHH", pending)
        data = bytes(pending[8:size])
        del pending[:size]
        return obj, objects[obj], op, struct.unpack(f"={len(data)//4}I", data)

    def process():
        nonlocal top, shell, surface, pointer, frame, buffer, opaque, requested, configured
        obj, kind, op, a = message()
        if kind == "wl_display" and op == 1:
            objects[a[0]] = "registry"
            for i, (name, version) in enumerate(globals_.items(), 1):
                send(a[0], 0, words(i) + string(name) + words(version))
        elif kind == "wl_display" and op == 0:
            send(a[0], 0, words(1))
            send(1, 1, words(a[0]))
        elif kind == "registry":
            name = list(globals_)[a[0]-1]
            objects[a[-1]] = name
            if name in ("wl_seat", "ext_background_effect_manager_v1"):
                send(a[-1], 0, words(1))
        elif kind == "wl_compositor":
            if op == 0:
                surface = a[0]
                objects[surface] = "surface"
            else:
                objects[a[0]] = "region"
        elif kind == "region" and op == 1:
            regions[obj] = a
        elif kind == "xdg_wm_base" and op == 2:
            shell = a[0]
            objects[shell] = "shell"
        elif kind == "shell" and op == 1:
            top = a[0]
            objects[top] = "top"
        elif kind == "wl_seat" and op == 0:
            pointer = a[0]
            objects[pointer] = "pointer"
        elif kind == "org_kde_kwin_blur_manager":
            if op == 0:
                objects[a[0]] = "blur"
            else:
                requested = False
        elif kind == "blur" and op == 0:
            requested = True
        elif kind == "ext_background_effect_manager_v1" and op == 1:
            objects[a[0]] = "effect"
        elif kind == "effect" and op == 1:
            requested = bool(a[0])
        elif kind == "wl_shm":
            objects[a[0]] = "pool"
        elif kind == "pool" and op == 0:
            buf, offset, w, h, stride, fmt = a
            assert (offset, w, h, stride, fmt) == (0, 1200, 780, 4800, 0)
            buffers[buf] = fds[-1]
            objects[buf] = "buffer"
        elif kind == "surface":
            if op == 1:
                buffer = a[0]
            elif op == 3:
                frame = a[0]
            elif op == 4:
                opaque = regions[a[0]]
            elif op == 6:
                if not configured:
                    configured = True
                    configure(False)
                else:
                    return True
        return False

    def check_frame(expected):
        nonlocal frame
        while not process():
            pass
        assert buffer is not None, "no buffer attached before commit"
        pixels = os.pread(buffers[buffer], 4800 * 780, 0)
        assert len(pixels) == 4800 * 780
        assert pixels[4 * (1200*64 + 6) + 3] == expected
        assert requested == (expected != 255 and extension is not None)
        assert opaque is not None, "opaque region was never committed"
        x, y, w, h = opaque
        assert w > 0 and h > 0
        if expected == 255:
            assert opaque == (0, 0, 1200, 780)
        else:
            assert pixels[4 * (1200*134 + 300) + 3] == 217
            assert pixels[4 * (1200*64 + 6):4 * (1200*64 + 6)+4] == bytes([20,12,8,191])
        for row in range(y, y+h):
            start = (1200 * row + x)*4
            assert min(pixels[start+3:start+w*4:4]) == 255
        send(buffer, 0)
        if frame is not None:
            send(frame, 0, words(0))
            send(1, 1, words(frame))
            frame = None

    try:
        check_frame(alpha)
        configure(True)
        # Keep the peer responsive during suspension. No surface commit is allowed.
        end = time.monotonic() + 0.4
        while time.monotonic() < end:
            if pending or select.select([sock], [], [], 0.05)[0]:
                assert not process(), "frame while suspended"
        configure(False)
        check_frame(alpha)
        click(1020, 365)  # HC Dark
        check_frame(255)
        click(810, 365)   # Dark
        check_frame(alpha)
        send(top, 1)
        assert proc.wait(timeout=4) == 0
        print(f"PASS {desktop} ARGB8888 alpha={alpha} advertised={extension} "
              f"blur_request={requested} opaque_region suspend→resume→HC→dark")
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        for fd in fds:
            os.close(fd)
        sock.close()


if __name__ == "__main__":
    exercise(sys.argv[1], "Hyprland", "ext_background_effect_manager_v1", 191)
    exercise(sys.argv[1], "Hyprland", None, 191)
    exercise(sys.argv[1], "KDE", "org_kde_kwin_blur_manager", 191)
    exercise(sys.argv[1], "GNOME", None, 255)
    exercise(sys.argv[1], "GNOME", "org_kde_kwin_blur_manager", 255)
    exercise(sys.argv[1], "KDE", None, 191)
    exercise(sys.argv[1], "unknown", None, 255)
