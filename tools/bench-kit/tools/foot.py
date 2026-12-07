"""foot.py: helpers for the on-foot work (character with no car): the player's objects, a high-rate recorder of every
position copy, and a memory-scanner style snapshot/compare for the health search. Read and write from outside only."""
import ctypes
import os
import struct
import subprocess
import time

import numpy as np

import noclip as n

HERE = os.path.dirname(os.path.abspath(__file__))


def objs(h):
    b = n.image_base(h)
    P = n.pointer(h, b + n.IMG_CHILD)
    O = n.pointer(h, P + 0x38) if n.LO <= P < n.HI else 0
    B = n.pointer(h, O + 0x20) if n.LO <= O < n.HI else 0
    return b, P, O, (B if n.LO <= B < n.HI else 0)


def raw(h, a, size):
    buf = np.empty(size, dtype=np.uint8)
    return buf if n.read(h, a, buf, size) else None


def f32(h, a, k=1):
    buf = raw(h, a, 4 * k)
    return buf.view(np.float32).astype(float) if buf is not None else np.full(k, np.nan)


def wr(h, a, data):
    return n.k32.WriteProcessMemory(h, ctypes.c_void_p(a), data, len(data), None)


def row(x, y, z):
    cx, cy = round(x / n.CELL), round(y / n.CELL)
    return np.array([x - cx * n.CELL, y - cy * n.CELL, z], dtype=np.float32).tobytes() + np.array([cx, cy], dtype=np.int16).tobytes()


def cam(h):
    return n.values(h, np.array([n.CAMERA], dtype=np.uint64))[0].astype(float)


def shot(name):
    subprocess.Popen(['powershell', '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', os.path.join(HERE, 'shot.ps1'),
                      '-Out', os.path.join(HERE, name), '-Width', '640'], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def sample(h):
    """One sample: time, P row, O row, body ptr, body row, body vel, camera."""
    b, P, O, B = objs(h)
    out = [time.time(), *n.world_of(h, P + 0x70), *n.world_of(h, O + 0x80), float(B)]
    if B:
        out += [*n.world_of(h, B + 0xc0), *f32(h, B + 0xd0, 3)]
    else:
        out += [np.nan] * 6
    out += list(cam(h))
    return out


def record(h, secs, every=0.005, log=None, tag=''):
    rows, end = [], time.time() + secs
    while time.time() < end:
        rows.append(sample(h))
        time.sleep(every)
    a = np.array(rows)
    if log:
        for r in a[:: max(1, len(a) // 40)]:
            log(f'{tag} t{r[0] - a[0, 0]:6.3f} P {r[1]:9.2f} {r[2]:9.2f} {r[3]:6.2f} O {r[4]:9.2f} {r[5]:9.2f} {r[6]:6.2f} '
                f'body {int(r[7]):#x} B {r[8]:9.2f} {r[9]:9.2f} {r[10]:6.2f} v {r[11]:6.2f} {r[12]:6.2f} {r[13]:6.2f} cam z {r[16]:6.2f}')
    return a


# ---------- memory scanner ----------
def reachable(h, roots, depth=2, size=0x800, cap=4000):
    """Objects reachable from roots by 8-byte pointers into the title window (each read `size` bytes)."""
    seen, frontier = {}, list(roots)
    for d in range(depth + 1):
        nxt = []
        for a in frontier:
            if a in seen or len(seen) >= cap:
                continue
            buf = raw(h, a, size)
            if buf is None:
                buf = raw(h, a, 0x100)
                if buf is None:
                    continue
            seen[a] = len(buf)
            q = buf[: len(buf) // 8 * 8].view(np.uint64)
            for v in q[(q >= n.LO) & (q < n.HI)]:
                v = int(v) & ~0xF
                if v not in seen:
                    nxt.append(v)
        frontier = nxt
    return sorted(seen.items())


def snap(h, blocks):
    return {a: raw(h, a, s) for a, s in blocks}


def decreased(s0, s1, keep=None):
    """Addresses (and kind) whose value went down between two snapshots: LE float, BE float, LE int32, LE int16."""
    out = set()
    for a, b0 in s0.items():
        b1 = s1.get(a)
        if b0 is None or b1 is None or len(b0) != len(b1):
            continue
        m = len(b0) // 4 * 4
        x0, x1 = b0[:m].view('<f4'), b1[:m].view('<f4')
        ok = np.isfinite(x0) & np.isfinite(x1) & (x0 > 1) & (x0 < 100000) & (x1 < x0) & (x1 > 0.3 * x0) & (x0 - x1 > 0.05)
        out |= {(a + 4 * int(i), 'f') for i in np.flatnonzero(ok)}
        x0, x1 = b0[:m].view('>f4'), b1[:m].view('>f4')
        ok = np.isfinite(x0) & np.isfinite(x1) & (x0 > 1) & (x0 < 100000) & (x1 < x0) & (x1 > 0.3 * x0) & (x0 - x1 > 0.05)
        out |= {(a + 4 * int(i), 'F') for i in np.flatnonzero(ok)}
        x0, x1 = b0[:m].view('<i4'), b1[:m].view('<i4')
        ok = (x0 > 1) & (x0 < 100000) & (x1 < x0) & (x1 > 0)
        out |= {(a + 4 * int(i), 'i') for i in np.flatnonzero(ok)}
        x0, x1 = b0[: len(b0) // 2 * 2].view('<i2'), b1[: len(b0) // 2 * 2].view('<i2')
        ok = (x0 > 1) & (x1 < x0) & (x1 > 0)
        out |= {(a + 2 * int(i), 'h') for i in np.flatnonzero(ok)}
    return out if keep is None else out & keep


def value(h, a, kind):
    fmt = {'f': '<f', 'F': '>f', 'i': '<i', 'h': '<h'}[kind]
    buf = raw(h, a, struct.calcsize(fmt))
    return struct.unpack(fmt, buf.tobytes())[0] if buf is not None else None


F0 = np.zeros(4, np.float32).tobytes()


def hover(h, P, O, tgt, vel=(0.0, 0.0, 0.0), bias=0.5, draw=None, pinned=False):
    """One write of the character at world `tgt` moving at `vel`: P/O rows, and when the physics body exists its
    position copies (+0xc0 cell form at the body's own offset +0x140, +0x210 and +0x250 world) and its velocity
    (+0xd0, +0x150, +0x170; vz + `bias` keeps it from settling), angular velocity 0. Returns (body, z the game had in
    the P row just before this write).
    pinned=True (hover_pinned with the remote's pins live): the 8 rows the pins hold (P/O rows, the body's +0xc0,
    +0x210, +0x250, +0xd0, +0x150, +0x170) are left to the pins; only the angular velocity rows, which no pin holds,
    are written here. Each outside WriteProcessMemory makes the kernel check the page under the game's address-space
    lock, which the layer's GetWriteWatch takes exclusively: 11 writes a pass at 200 passes a second kept the layer's
    submitting threads waiting (cam-city, 2026-12-04: median frame 95 -> 88 ms with this, one run)."""
    pre = n.world_of(h, P + 0x70)[2]
    B = n.pointer(h, O + 0x20)
    tgt = np.asarray(tgt, dtype=np.float64)
    if n.LO <= B < n.HI:
        if not pinned:
            off = f32(h, B + 0x140, 3)
            if not (np.isfinite(off).all() and np.abs(off).max() < 3):
                off = np.zeros(3)
            wr(h, B + 0xc0, row(*(tgt + off)))
            w = np.array(tgt, np.float32).tobytes()
            wr(h, B + 0x210, w), wr(h, B + 0x250, w)
            v = np.array([vel[0], vel[1], vel[2] + bias, 0], np.float32).tobytes()
            for o in (0xd0, 0x150, 0x170):
                wr(h, B + o, v)
        for o in (0xe0, 0x160, 0x180):
            wr(h, B + o, F0)
    else:
        B = 0
    if not pinned:
        r = row(*(tgt if draw is None else draw))      # ours: draw = where the character is drawn (P/O rows), the body at tgt
        wr(h, P + 0x70, r), wr(h, O + 0x80, r)
    return B, pre


class Pins:
    """The layer's remote block (DARNER_REMOTE, tools\remote-name.txt) holding the rows foot.hover writes: pins 0-1
    P/O rows (fixed addresses), 2-7 the body's +0xc0, +0x210, +0x250, +0xd0, +0x150, +0x170. on=3: written at every
    Present and every pad poll (8 ms). The body pins follow [O+0x20]: cleared in the same update when it changes or is 0."""
    def __init__(self):
        self.r, self.body, self.updates = None, 0, 0
        try:
            import vremote
            name = open(os.path.join(HERE, 'remote-name.txt')).read().strip()
            r = vremote.Remote(name)
            if r.ready():
                self.r = r
        except Exception as e:
            print(f'pins: off ({e})', flush=True)

    def update(self, P, O, B, tgt, vel, bias, off, draw=None):
        if not self.r:
            return
        r = row(*(tgt if draw is None else draw))
        with self.r.pins() as p:
            p.set(0, P + 0x70, r, on=3)
            p.set(1, O + 0x80, r, on=3)
            if B:
                w = np.array(tgt, np.float32).tobytes()
                v = np.array([vel[0], vel[1], vel[2] + bias, 0], np.float32).tobytes()
                for i, (o, d) in enumerate(((0xc0, row(*(tgt + off))), (0x210, w), (0x250, w), (0xd0, v), (0x150, v), (0x170, v)), 2):
                    p.set(i, B + o, d, on=3)
            elif self.body:
                for i in range(2, 8):
                    p.clear(i)
        self.body = B
        self.updates += 1

    def applied(self):
        return [self.r.pin_status(i) for i in range(8)] if self.r else []

    def off(self):
        if self.r:
            self.r.clear_pins()


def hover_pinned(h, P, O, tgt, vel, bias, pins, draw=None):
    """foot.hover plus the same rows into the pins (the body pins only while [O+0x20] is that body). With the pins
    live, hover writes only the rows no pin holds (see hover's pinned)."""
    B, pre = hover(h, P, O, tgt, vel, bias, draw, pinned=pins.r is not None)
    tgt = np.asarray(tgt, dtype=np.float64)
    off = np.zeros(3)
    if B:
        off = f32(h, B + 0x140, 3)
        if not (np.isfinite(off).all() and np.abs(off).max() < 3):
            off = np.zeros(3)
        if n.pointer(h, O + 0x20) != B:
            B = 0
    pins.update(P, O, B, tgt, vel, bias, off, draw)
    return B, pre
