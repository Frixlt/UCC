"""B2 Linux protocol smoke test. Run with the path to ucc-ui. No real display or system bus."""
# SPDX-License-Identifier: GPL-3.0-or-later
import array
import resource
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


def exercise(binary, desktop, extension, alpha, battery=False):
    # A minimal in-process Wayland peer. Inspect the actual FD sent by wl_shm.
    sock, client = socket.socketpair()
    sock.settimeout(4)
    env = dict(os.environ, XDG_CURRENT_DESKTOP=desktop, WAYLAND_DISPLAY="ucc-mock", XDG_SESSION_TYPE="wayland", DBUS_SESSION_BUS_ADDRESS="unix:path=/nonexistent/ucc-b2-mock", DISPLAY="", WAYLAND_SOCKET=str(client.fileno()),
               DBUS_SYSTEM_BUS_ADDRESS="unix:path=/nonexistent/ucc-b2-mock")
    proc = subprocess.Popen([binary,"--mock-battery" if battery else "--mock-window"], pass_fds=(client.fileno(),), env=env)
    client.close()
    objects = {1: "wl_display"}
    globals_ = {"wl_compositor": 4, "wl_shm": 1, "xdg_wm_base": 6, "wl_seat": 5,"wl_subcompositor":1, "zxdg_decoration_manager_v1":1, "wl_output":4, "wp_viewporter":1,"wp_fractional_scale_manager_v1":1}
    if extension:
        globals_[extension] = 1
    pending = bytearray()
    fds = []
    damage=[]
    pool={}
    scale=[]
    keyboards=[]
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
        states = words(4, 9) if suspended else words(4,4)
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
            if name=="wl_output":
                send(a[-1],0,words(0,0,320,220,0)+string("UCC")+string("mock")+words(0))
                send(a[-1],1,words(3,1920,1080,60000))
                send(a[-1],3,words(1))
                send(a[-1],2)
            if name=="wl_shm":
                send(a[-1],0,words(0))
                send(a[-1],0,words(1))
            if name in ("wl_seat", "ext_background_effect_manager_v1"):
                send(a[-1], 0, words(3))
        elif kind == "zxdg_decoration_manager_v1" and op==1:
            objects[a[0]]="decoration"
            send(a[0],0,words(2))
        elif kind == "wp_viewporter" and op==1:
            objects[a[0]]="viewport"
        elif kind == "wp_fractional_scale_manager_v1" and op==1:
            objects[a[0]]="scale"
            scale.append(a[0])
            send(a[0],0,words(120))
        elif kind == "wl_compositor":
            if op == 0:
                objects[a[0]] = "surface"
            else:
                objects[a[0]] = "region"
        elif kind == "region" and op == 1:
            regions[obj] = a
        elif kind == "xdg_wm_base" and op == 2:
            shell = a[0]
            surface=a[1]
            objects[shell] = "shell"
        elif kind == "shell" and op == 1:
            top = a[0]
            objects[top] = "top"
        elif kind=="wl_seat" and op==1:
            objects[a[0]]="keyboard"
            keyboards.append(a[0])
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
            pool[a[0]]=fds[-1]
        elif kind == "pool" and op == 0:
            buf, offset, w, h, stride, fmt = a
            buffers[buf] = (pool[obj],offset,w,h,stride,fmt)
            objects[buf] = "buffer"
        elif kind == "surface" and obj==surface:
            if op == 1:
                buffer = a[0]
            elif op == 3:
                frame = a[0]
            elif op == 4:
                opaque = regions.get(a[0])
            elif op==9:
                damage.append(a)
            elif op == 6:
                if not configured:
                    configured = True
                    configure(False)
                elif buffer:
                    return True
        return False


    try:
        usage=resource.getrusage(resource.RUSAGE_CHILDREN)
        start=time.monotonic()
        frames=1 if battery else 80
        full=0
        for i in range(frames):
            damage.clear()
            while not process():
                pass
            fd,offset,w,h,stride,fmt=buffers[buffer]
            assert fmt==0 and (w,h)==(1200,780),buffers
            pixel=os.pread(fd,4,offset+stride*64+4*6)
            assert pixel[3]==alpha,(i,pixel,alpha)
            if i==0:
                send(keyboards[-1],1,words(4,surface,0))
            if i>=4 and not (damage and all(0<a[2]<660 and a[3]<=102 for a in damage)):
                full+=1
                print("data refresh",i,damage)
            if i in (0,5,9):
                print(desktop,i, "ARGB",pixel[3],"blur",requested,"damage",damage,flush=True)
            send(buffer,0)
            buffer=None
            if frame:
                send(frame,0,words(i*80))
                send(1,1,words(frame))
                frame=None
        duration=time.monotonic()-start
        assert full==0,full
        if battery:
            end=time.monotonic()+2.3
            while time.monotonic()<end:
                if pending or select.select([sock],[],[],0.025)[0]:
                    assert not process(),"unexpected battery redraw"
            print("Battery: 0 frames for 2.3s after initial data")
        send(keyboards[-1],2,words(5,surface))
        end=time.monotonic()+2.15
        while time.monotonic()<end:
            if pending or select.select([sock],[],[],0.025)[0]:
                assert not process(),"unexpected frame after focus loss"
        print(desktop,"idle (unfocused): no frames")
        send(keyboards[-1],1,words(6,surface,0))
        assert requested==(alpha!=255)
        assert scale
        send(scale[-1],0,words(150))
        while not process():
            pass
        assert buffers[buffer][2:4]==(1500,975),buffers[buffer]
        print(desktop,"fractional scale 1.25 OK")
        send(top,1)
        end=time.monotonic()+3
        while proc.poll() is None and time.monotonic()<end:
            if pending or select.select([sock],[],[],0.025)[0]:
                try:
                    process()
                except (AssertionError,ConnectionResetError,BrokenPipeError):
                    break
        assert proc.wait(timeout=2)==0
        used=resource.getrusage(resource.RUSAGE_CHILDREN)
        cost=used.ru_utime+used.ru_stime-usage.ru_utime-usage.ru_stime
        if not battery: print(f"{desktop} total child CPU {cost:.4f}s / {duration:.3f}s active = {100*cost/duration:.2f}% of one core (includes start/stop, mock IPC)")
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        for fd in fds:
            os.close(fd)
        sock.close()


if __name__=="__main__":
    for desktop,alpha in [("Hyprland",191),("KDE",191),("GNOME",255)]:
        exercise(sys.argv[1],desktop,"org_kde_kwin_blur_manager",alpha)
    exercise(sys.argv[1],"Hyprland","org_kde_kwin_blur_manager",191,True)
