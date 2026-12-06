"""camloop.py: closed-loop chase camera through the replay table (used by noclip.py; test: noclip.py camera ...).

start-game-car.ps1 (default since 2026-11-30 18:xx) fills the replay with one step every 100 ms from NudgeFrom for
NudgeSeconds, neutral but with a unique marker in rx: 0.001 + i * 0.000001 (camera-loop.txt: first ms and count;
launch-time.txt: launch time). The layer (gameinput.rs, mod padtape) reads the file once into a Vec of steps in its own
heap and plays each step when its ms has passed, so rx of a step not yet played can be changed from outside.
find(): scans darner.exe's private read-write memory OUTSIDE the title's window for the markers at a constant
stride, verifies hundreds of them and the ms value beside each, and only then returns the table.
Writes touch only the rx float of verified marker steps; "neutral" puts the marker itself back."""
import json
import os
import struct
import time

import numpy as np

import noclip as n

HERE = os.path.dirname(os.path.abspath(__file__))
CACHE = os.path.join(HERE, 'camera-table.json')
REPLAY_ZERO = 3.0          # seconds from launch to the replay clock's zero (the title's first pad poll), roughly


def marker(i):
    return float(np.float32(0.001 + i * 0.000001))


def bits(f):
    return struct.unpack('<I', struct.pack('<f', f))[0]


def other_regions(h):
    """Committed private read-write memory of darner.exe outside the title's window."""
    addr, m = 0x10000, n.MBI()
    while addr < 0x7FFF_FFFF_0000 and n.k32.VirtualQueryEx(h, n.ctypes.c_void_p(addr), n.ctypes.byref(m), n.ctypes.sizeof(m)):
        base, size = m.BaseAddress or 0, m.RegionSize
        if (m.State == 0x1000 and m.Type == 0x20000 and (m.Protect & 0xFF) == 0x04 and not m.Protect & 0x100
                and not (n.LO <= base < n.HI)):
            yield base, size
        addr = base + size


def read_u32(h, a, count):
    buf = np.empty(4 * count, dtype=np.uint8)
    return buf.view(np.uint32) if n.read(h, a, buf, 4 * count) else None


def find(h, pid, quiet=False):
    try:
        first_ms, count = (int(v) for v in open(os.path.join(HERE, 'camera-loop.txt')).read().split())
        launch = float(open(os.path.join(HERE, 'launch-time.txt')).read().strip().replace(',', '.'))
    except (OSError, ValueError):
        return None
    try:
        c = json.load(open(CACHE))
        if c['pid'] == pid and verify(h, c, 200):
            c['launch'] = launch
            return c
    except (OSError, ValueError, KeyError):
        pass
    want0, want1 = bits(marker(0)), bits(marker(1))
    began = time.time()
    for base, size in other_regions(h):
        for a in range(base, base + size, 1 << 26):
            k = min(1 << 26, base + size - a)
            buf = np.empty(k, dtype=np.uint8)
            if not n.read(h, a, buf, k):
                continue
            u = buf[: k // 4 * 4].view(np.uint32)
            for i in np.flatnonzero(u == want0):
                for stride in range(8, 257, 4):
                    j = i + stride // 4
                    if j < len(u) and u[j] == want1:
                        t = {'pid': pid, 'rx': a + 4 * int(i), 'stride': stride, 'count': count, 'first_ms': first_ms}
                        t['ms_off'] = ms_offset(h, t)
                        if t['ms_off'] is not None and verify(h, t, min(count, 400)):
                            json.dump(t, open(CACHE, 'w'))
                            t['launch'] = launch
                            if not quiet:
                                print(f'camera loop: replay table at {t["rx"]:#x}, stride {stride}, ms at {t["ms_off"]:+d}, '
                                      f'{count} steps, found in {time.time() - began:.0f} s')
                            return t
    return None


def ms_offset(h, t):
    """The offset (from rx) of the u64 holding the step's ms: equals first_ms for step 0 and +100 for step 1."""
    for off in range(-t['stride'], t['stride'], 8):
        b0 = np.empty(8, dtype=np.uint8)
        b1 = np.empty(8, dtype=np.uint8)
        if n.read(h, t['rx'] + off, b0, 8) and n.read(h, t['rx'] + t['stride'] + off, b1, 8):
            if int(b0.view(np.uint64)[0]) == t['first_ms'] and int(b1.view(np.uint64)[0]) == t['first_ms'] + 100:
                return off
    return None


def verify(h, t, upto):
    """Markers (or values this tool wrote: |rx| <= 1) and ms values of the first `upto` steps are as expected."""
    s = t['stride']
    buf = np.empty(s * upto + 16, dtype=np.uint8)
    lo = min(0, t['ms_off'])
    if not n.read(h, t['rx'] + lo, buf, len(buf)):
        return False
    for i in range(0, upto, max(1, upto // 100)):
        rx = buf[i * s - lo: i * s - lo + 4].view(np.float32)[0]
        ms = int(buf[i * s + t['ms_off'] - lo: i * s + t['ms_off'] - lo + 8].view(np.uint64)[0])
        if ms != t['first_ms'] + 100 * i or not (abs(rx) <= 1.0):
            return False
    return True


def find_cursor(h, t, lines_before, total_steps):
    """UNTESTED. The layer's Replay struct: steps: Vec (ptr, cap, len) and `at` (the index of the next step to play).
    The Vec's buffer starts lines_before elements before marker step 0, at an unknown offset of rx inside an element;
    look for a u64 equal to such a start followed (within 4 words) by total_steps (len); then `at` is a usize within
    the next 8 words whose value lies in 0..total_steps. Returns (address of at, buffer start) or None.
    With `at` the replay's 'now' is exact, so buttons can be pressed in the very next steps."""
    starts = {t['rx'] - off - lines_before * t['stride']: off for off in range(0, t['stride'], 4)}
    for base, size in other_regions(h):
        for a in range(base, base + size, 1 << 26):
            k = min(1 << 26, base + size - a)
            buf = np.empty(k, dtype=np.uint8)
            if not n.read(h, a, buf, k):
                continue
            q = buf[: k // 8 * 8].view(np.uint64)
            for s in starts:
                for i in np.flatnonzero(q == np.uint64(s)):
                    near = q[i + 1:i + 5]
                    if total_steps in near.tolist():
                        for j in range(i + 1, min(len(q), i + 12)):
                            if 0 < int(q[j]) < total_steps:
                                # the cursor moves on by one step per 100 ms: check it over 0.5 s
                                b0, b1 = np.empty(8, dtype=np.uint8), np.empty(8, dtype=np.uint8)
                                n.read(h, a + 8 * j, b0, 8)
                                time.sleep(0.5)
                                n.read(h, a + 8 * j, b1, 8)
                                if 3 <= int(b1.view(np.uint64)[0]) - int(b0.view(np.uint64)[0]) <= 8:
                                    return a + 8 * j, s
    return None


def press(h, t, cursor_at, field, value, seconds, lines_before):
    """UNTESTED. Writes `field` (offset from rx: buttons -20 (u32), lt -16, rt -12, lx -8, ly -4, rx 0, ry +4) into the
    steps the layer will play next, for `seconds`, using the exact cursor (find_cursor)."""
    b = np.empty(8, dtype=np.uint8)
    if not n.read(h, cursor_at, b, 8):
        return False
    nxt = int(b.view(np.uint64)[0]) - lines_before + 1          # marker index of the next step to play (+1 margin)
    data = struct.pack('<I', value) if field == -20 else struct.pack('<f', value)
    for i in range(max(0, nxt), min(t['count'], nxt + int(seconds * 10))):
        n.k32.WriteProcessMemory(h, n.ctypes.c_void_p(t['rx'] + field + i * t['stride']), data, 4, None)
    return True


class Loop:
    """About 10 times a second: steer the camera's view bearing to a wanted heading with the right stick."""
    GAIN = 0.012             # rx per degree of error above BASE (clamped to 1)
    BASE = 0.4               # measured in a car: rx 0.5 turns the view ~6 deg/s, rx 1.0 ~110-150 deg/s (clockwise for +)
    MIN = 0.3                # the smallest push known to register
    DEAD = 3.0               # degrees
    SIGN = 1.0               # +1: positive rx turns the view bearing clockwise (fixed by `camera test`)
    QUIET = 30.0             # seconds without a push: give a minimal one (keeps the idle cinematic camera away)

    # Pitch (UNTESTED, off unless camera-pitch.txt exists: "SIGN TARGET_DEG [BASE GAIN]"): right-stick y = rx + 4 in
    # each step (PadState repr(C): buttons, lt, rt, lx, ly, rx, ry). Pitch = how far the camera looks down at the car,
    # atan((cam z - car z) / horizontal distance). SIGN +1: positive ry raises the camera (looks down more): to measure.
    PITCH = None

    def __init__(self, h, c, t, active=True):
        self.h, self.c, self.t = h, c, t
        self.active = active          # False: only log what the game's own camera does (no stick writes)
        self.last = 0.0
        self.pushed = time.time()
        self.log = None
        sign = os.path.join(HERE, 'camera-sign.txt')
        if os.path.exists(sign):
            self.SIGN = float(open(sign).read().split()[0])
        pf = os.path.join(HERE, 'camera-pitch.txt')
        if os.path.exists(pf):
            v = [float(x) for x in open(pf).read().split()[:4]]
            self.PITCH = (v[0], v[1], v[2] if len(v) > 2 else 0.4, v[3] if len(v) > 3 else 0.02)
        os.makedirs(os.path.join(HERE, 'drives'), exist_ok=True)
        self.log = open(os.path.join(HERE, 'drives', time.strftime('camlog-%Y%m%d-%H%M%S.csv')), 'w', buffering=1)
        self.log.write('t,want_heading,bearing,error,rx,pitch,ry\n')

    def pitch(self):
        car = n.world_of(self.h, self.c['owner'])
        cam = n.values(self.h, np.array([n.CAMERA], dtype=np.uint64))[0].astype(np.float64)
        d = float(np.hypot(*(car[:2] - cam[:2])))
        return float(np.degrees(np.arctan2(cam[2] - car[2], d))) if d > 0 else 0.0

    def write_ry(self, ry):
        """ry into the same steps as write() (rx + 4); 0 is neutral (the markers are only in rx)."""
        if getattr(self, 'remote', None):
            self.cur_ry = ry
            self.remote.pad(0, rx=getattr(self, 'cur_rx', 0.0), ry=self.cur_ry)
            return
        t = self.t
        now = (time.time() - t['launch'] - REPLAY_ZERO) * 1000
        i0 = max(0, int((now - 3000 - t['first_ms']) / 100))
        i1 = min(t['count'], int((now + 3000 - t['first_ms']) / 100) + 1)
        for i in range(i0, i1):
            n.k32.WriteProcessMemory(self.h, n.ctypes.c_void_p(t['rx'] + 4 + i * t['stride']),
                                     struct.pack('<f', ry), 4, None)

    def bearing(self):
        car = n.world_of(self.h, self.c['owner'])
        cam = n.values(self.h, np.array([n.CAMERA], dtype=np.uint64))[0].astype(np.float64)
        d = car[:2] - cam[:2]
        return float(np.degrees(np.arctan2(d[1], d[0])))

    def write_field(self, field, value, before=3.0, after=3.0):
        """A float (or the u32 buttons at field -20) into the steps from `before` s before to `after` s after the
        replay's now. Fields from rx: buttons -20, lt -16, rt -12, lx -8, ly -4, ry +4."""
        t = self.t
        now = (time.time() - t['launch'] - REPLAY_ZERO) * 1000
        i0 = max(0, int((now - before * 1000 - t['first_ms']) / 100))
        i1 = min(t['count'], int((now + after * 1000 - t['first_ms']) / 100) + 1)
        data = struct.pack('<I', int(value)) if field == -20 else struct.pack('<f', value)
        for i in range(i0, i1):
            n.k32.WriteProcessMemory(self.h, n.ctypes.c_void_p(t['rx'] + field + i * t['stride']), data, 4, None)

    def write(self, rx):
        """rx into every marker step from 3 s before to 3 s after the replay's now; 0 puts the markers back."""
        if getattr(self, 'remote', None):                # -Remote: rx and ry as one mode-1 pad record per tick
            self.cur_rx = rx
            self.remote.pad(0, rx=self.cur_rx, ry=getattr(self, 'cur_ry', 0.0))
            return 1
        t = self.t
        now = (time.time() - t['launch'] - REPLAY_ZERO) * 1000
        i0 = max(0, int((now - 3000 - t['first_ms']) / 100))
        i1 = min(t['count'], int((now + 3000 - t['first_ms']) / 100) + 1)
        for i in range(i0, i1):
            v = marker(i) if rx == 0 else rx
            n.k32.WriteProcessMemory(self.h, n.ctypes.c_void_p(t['rx'] + i * t['stride']),
                                     struct.pack('<f', v), 4, None)
        return i1 - i0

    def step(self, heading):
        """Call often; acts every 0.1 s. Returns (error degrees, rx) when it acted."""
        if time.time() - self.last < 0.1 or heading is None:
            return None
        self.last = time.time()
        err = ((heading - self.bearing() + 180) % 360) - 180
        if abs(err) < self.DEAD:
            rx = 0.0
            if time.time() - self.pushed > self.QUIET:
                rx = self.MIN * (1 if err >= 0 else -1) * self.SIGN * -1
                self.pushed = time.time()
        else:
            # clockwise is a negative change of bearing (heading counts anticlockwise from +x)
            rx = -np.sign(err) * self.SIGN * min(1.0, self.BASE + self.GAIN * abs(err))
            self.pushed = time.time()
        if self.active:
            self.write(float(rx))
        else:
            # log-only: no steering; only a 0.3 push for one tick every QUIET s (keeps the idle cinematic camera away)
            if time.time() - self.pushed > self.QUIET:
                self.write(self.MIN)
                self.pushed = time.time()
                self.restore = True
            elif getattr(self, 'restore', False):
                self.write(0.0)
                self.restore = False
            rx = 0.0
        ry, pitch = 0.0, self.pitch()
        if self.PITCH and self.active:
            sign, target, base, gain = self.PITCH
            pe = target - pitch
            ry = 0.0 if abs(pe) < 2 else float(np.sign(pe) * sign * min(1.0, base + gain * abs(pe)))
            self.write_ry(ry)
        if self.log:
            self.log.write(f'{time.time():.2f},{heading:.1f},{self.bearing():.1f},{err:.1f},{rx:.2f},{pitch:.1f},{ry:.2f}\n')
        return err, float(rx)

    def stop(self):
        if getattr(self, 'remote', None):
            self.remote.real(0)                          # back to the replay's state (mode 0)
        if self.active:
            self.write(0.0)
        if self.PITCH:
            self.write_ry(0.0)
        if self.log:
            self.log.close()
            self.log = None
