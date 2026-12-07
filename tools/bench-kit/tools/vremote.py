"""vremote.py - tool-side reference client for the DARNER_REMOTE shared-memory block.

The layer (darner-gpu remote.rs) creates a named file mapping of 0x2000 bytes when the
title runs with DARNER_REMOTE=<name>. This client opens the same mapping and:
  reads  : the first part (magic, frames, polls, window, pad_seen, patch_status, tags_seen,
           pin_status)
  writes : the second part (pad records at 0x400, shot request at 0x600, pin table at 0xA00,
           patch_seq/heartbeat at 0x1E40/0x1E44, patch table at 0x1E80, tags at 0x1FC0)
All fields are little-endian. Standard library only.

Tags (layer version 3) label the benchmark record's rows (DARNER_BENCH_CSV): call
tags(segment, x, y, z, heading, speed, spare) whenever the route moves on; the layer copies
the record at each Present into every row until the next. A record left in the block from
before the layer opened it is not taken (the tool's half outlives a run), so write again
after ready() turns true.

Patches (layer version 2, and only when the title runs with DARNER_REMOTE_PATCH=1 too)
replace up to 16 bytes of the title's code per entry. The layer keeps them only while the
heartbeat moves: call keep_alive() (or beat()) at least once a second from your own loop.
When it stands still for 2 s, or an entry is turned off, the title's own bytes go back.
Patch whole instructions with same-length replacements: a title thread running the bytes
while they change can fault.

    python vremote.py <name> status
    python vremote.py <name> press <slot> <button-name> [seconds]
    python vremote.py <name> real <slot>
    python vremote.py <name> shot <path>
    python vremote.py selftest
"""
import mmap
import os
import struct
import sys
import time

SIZE = 0x2000
MAGIC = 0x314D5256  # "VRM1"
VERSION = 3  # 3 has the tag record, 2 the patch table; 1 and 2 are still accepted by ready()
VERSIONS = (1, 2, 3)  # patch(), unpatch() and patches() raise on a version-1 layer; tags() is
                      # ignored by a layer before version 3

# --- layout (layer writes) ---
OFF_MAGIC = 0x000
OFF_VERSION = 0x004
OFF_PID = 0x008
OFF_FRAMES = 0x010
OFF_FRAME_MICROS = 0x018
OFF_POLLS = 0x020
OFF_WINDOW_LO = 0x028
OFF_WINDOW_HI = 0x030
OFF_SHOT_TAKEN = 0x038
PIN_AT_PRESENT, PIN_AT_POLL = 1, 2  # bits of a pin's on: written at every Present, at every 8 ms pad poll (build 3 onwards)
OFF_DRAWN = 0x050  # u64, draws so far as of the last Present (build 2 of the layer onwards)
OFF_PAD_SEEN = 0x040  # u32 x 4
OFF_PATCH_STATUS = 0x058  # u32 x 8 (version 2)
OFF_TAGS_SEEN = 0x078  # u32, the tags_seq of the last tag record the layer took (version 3)
OFF_PIN_STATUS = 0x080  # 64 x {u32 status, u32 applied}
# --- layout (tool writes) ---
OFF_PAD = 0x400  # 4 x 40 bytes
PAD_SIZE = 40
OFF_SHOT_REQUEST = 0x600
OFF_SHOT_PATH = 0x608
SHOT_PATH_MAX = 1016
OFF_PINS_SEQ = 0xA00
OFF_PIN = 0xA40  # 64 x 80 bytes
PIN_SIZE = 80
PIN_COUNT = 64
PIN_MAX_LEN = 64
OFF_PATCH_SEQ = 0x1E40
OFF_HEARTBEAT = 0x1E44
OFF_PATCH = 0x1E80  # 8 x 40 bytes {u64 address, u32 len, u32 on, u8 bytes[16], u8 reserved[8]}
PATCH_SIZE = 40
PATCH_COUNT = 8
PATCH_MAX_LEN = 16
OFF_TAGS = 0x1FC0  # the tags area, to the end of the block (version 3)
OFF_TAGS_SEQ = 0x1FC0  # u32 seqlock, then u32 segment, then f32 x, y, z, heading, speed, spare
TAGS_RECORD = 32  # bytes of the record; 0x1FE0..0x2000 reserved, zero
HEARTBEAT_STALE = 2.0  # seconds the layer lets the heartbeat stand still

PATCH_NEVER_TRIED = 0
PATCH_IN_PLACE = 1
PATCH_REFUSED = 2
PATCH_FAILED = 3
PATCH_PUT_BACK = 4
PATCH_STATUS_NAMES = {0: "never tried", 1: "in place", 2: "refused", 3: "failed",
                      4: "original put back"}

MENU = 1
VIEW = 2
A = 4
B = 8
X = 0x10
Y = 0x20
UP = 0x40
DOWN = 0x80
LEFT = 0x100
RIGHT = 0x200
LB = 0x400
RB = 0x800
LS = 0x1000
RS = 0x2000

BUTTON_NAMES = {
    "MENU": MENU, "VIEW": VIEW, "A": A, "B": B, "X": X, "Y": Y,
    "UP": UP, "DOWN": DOWN, "LEFT": LEFT, "RIGHT": RIGHT,
    "LB": LB, "RB": RB, "LS": LS, "RS": RS,
}

MODE_REAL = 0
MODE_SCRIPTED = 1
MODE_NONE = 2

_M32 = 0xFFFFFFFF


class Remote:
    def __init__(self, name):
        self.name = name
        self.mm = mmap.mmap(-1, SIZE, tagname=name, access=mmap.ACCESS_WRITE)
        self._last_beat = 0.0  # time.time() of this client's last beat()

    def close(self):
        self.mm.close()

    # ---- raw helpers ----
    def _u32(self, off):
        return struct.unpack_from("<I", self.mm, off)[0]

    def _u64(self, off):
        return struct.unpack_from("<Q", self.mm, off)[0]

    def _put_u32(self, off, v):
        struct.pack_into("<I", self.mm, off, v & _M32)

    # ---- readers ----
    def ready(self):
        return self._u32(OFF_MAGIC) == MAGIC and self._u32(OFF_VERSION) in VERSIONS

    def version(self):
        return self._u32(OFF_VERSION)

    def pid(self):
        return self._u32(OFF_PID)

    def frames(self):
        return self._u64(OFF_FRAMES)

    def frame_micros(self):
        return self._u64(OFF_FRAME_MICROS)

    def polls(self):
        return self._u64(OFF_POLLS)

    def drawn(self):
        """Draws the title has made so far, as of the last Present; 0 from a layer build without it."""
        return self._u64(OFF_DRAWN)

    def draws_per_frame(self, frames=8, timeout=5.0):
        """Average draws per frame over the next `frames` Presents (None if they do not come in time)."""
        f0, d0 = self.frames(), self.drawn()
        if not self.wait_frame(frames, timeout):
            return None
        f1, d1 = self.frames(), self.drawn()
        return (d1 - d0) / max(1, f1 - f0)

    def window(self):
        return (self._u64(OFF_WINDOW_LO), self._u64(OFF_WINDOW_HI))

    def shot_taken(self):
        return self._u32(OFF_SHOT_TAKEN)

    def pad_seen(self, slot):
        return self._u32(OFF_PAD_SEEN + 4 * slot)

    def pin_status(self, index):
        return struct.unpack_from("<II", self.mm, OFF_PIN_STATUS + 8 * index)

    # ---- pads ----
    def _write_pad(self, slot, mode, buttons, lt, rt, lx, ly, rx, ry):
        if not 0 <= slot < 4:
            raise ValueError("slot must be 0..3")
        base = OFF_PAD + PAD_SIZE * slot
        cur = self._u32(base)
        odd = (cur + 1) & _M32 if cur % 2 == 0 else (cur + 2) & _M32
        self._put_u32(base, odd)
        struct.pack_into("<IIffffff", self.mm, base + 4,
                         mode, buttons & _M32, lt, rt, lx, ly, rx, ry)
        struct.pack_into("<I", self.mm, base + 36, 0)
        even = (odd + 1) & _M32
        self._put_u32(base, even)
        return even

    def pad(self, slot, buttons=0, lt=0.0, rt=0.0, lx=0.0, ly=0.0, rx=0.0, ry=0.0):
        return self._write_pad(slot, MODE_SCRIPTED, buttons, lt, rt, lx, ly, rx, ry)

    def no_pad(self, slot):
        return self._write_pad(slot, MODE_NONE, 0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0)

    def real(self, slot):
        return self._write_pad(slot, MODE_REAL, 0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0)

    def wait_seen(self, slot, seq, timeout=5.0):
        end = time.time() + timeout
        while True:
            if self.pad_seen(slot) == seq:
                return True
            if time.time() >= end:
                return False
            time.sleep(0.002)

    def press(self, slot, buttons, seconds=0.1, timeout=5.0):
        s1 = self.pad(slot, buttons)
        ok1 = self.wait_seen(slot, s1, timeout)
        time.sleep(seconds)
        s2 = self.pad(slot, 0)
        ok2 = self.wait_seen(slot, s2, timeout)
        return ok1 and ok2

    # ---- pins ----
    def _pins_begin(self):
        cur = self._u32(OFF_PINS_SEQ)
        odd = (cur + 1) & _M32 if cur % 2 == 0 else (cur + 2) & _M32
        self._put_u32(OFF_PINS_SEQ, odd)
        return odd

    def _pins_end(self, odd):
        self._put_u32(OFF_PINS_SEQ, (odd + 1) & _M32)

    def _pin_write(self, index, address, data, on):
        if not 0 <= index < PIN_COUNT:
            raise ValueError("pin index must be 0..63")
        base = OFF_PIN + PIN_SIZE * index
        data = bytes(data)
        if on and not 1 <= len(data) <= PIN_MAX_LEN:
            raise ValueError("pin data must be 1..64 bytes")
        padded = data.ljust(PIN_MAX_LEN, b"\0")
        struct.pack_into("<QII", self.mm, base, address, len(data) if on else 0, on)
        self.mm[base + 16:base + 16 + PIN_MAX_LEN] = padded

    def set_pin(self, index, address, data, on=1):
        with self.pins() as p:
            p.set(index, address, data, on)

    def clear_pin(self, index):
        with self.pins() as p:
            p.clear(index)

    def clear_pins(self):
        with self.pins() as p:
            for i in range(PIN_COUNT):
                p.clear(i)

    def pins(self):
        return _PinBatch(self)

    # ---- patches (version 2, DARNER_REMOTE_PATCH=1) ----
    def patch_status(self, index):
        if not 0 <= index < PATCH_COUNT:
            raise ValueError("patch index must be 0..7")
        return self._u32(OFF_PATCH_STATUS + 4 * index)

    def _patches_begin(self):
        cur = self._u32(OFF_PATCH_SEQ)
        odd = (cur + 1) & _M32 if cur % 2 == 0 else (cur + 2) & _M32
        self._put_u32(OFF_PATCH_SEQ, odd)
        return odd

    def _patches_end(self, odd):
        self._put_u32(OFF_PATCH_SEQ, (odd + 1) & _M32)

    def _patch_write(self, index, address, data, on):
        if not 0 <= index < PATCH_COUNT:
            raise ValueError("patch index must be 0..7")
        base = OFF_PATCH + PATCH_SIZE * index
        data = bytes(data)
        if on and not 1 <= len(data) <= PATCH_MAX_LEN:
            raise ValueError("patch data must be 1..16 bytes")
        struct.pack_into("<QII", self.mm, base, address, len(data) if on else 0, on)
        self.mm[base + 16:base + 16 + PATCH_MAX_LEN] = data.ljust(PATCH_MAX_LEN, b"\0")
        self.mm[base + 32:base + 40] = b"\0" * 8

    def patch(self, index, address, data):
        """Asks for `data` (1..16 bytes) at `address` in the title's code; keep beating."""
        with self.patches() as p:
            p.set(index, address, data)

    def unpatch(self, index):
        """Turns entry `index` off: the layer puts the title's own bytes back."""
        with self.patches() as p:
            p.clear(index)

    def patches(self):
        return _PatchBatch(self)

    def _need_patches(self):
        if self.version() < 2:
            raise RuntimeError("layer version %d has no patch table (2 or later needed)"
                               % self.version())

    def heartbeat(self):
        return self._u32(OFF_HEARTBEAT)

    def beat(self):
        """Raises the heartbeat once; the layer keeps patches while it moves."""
        v = (self._u32(OFF_HEARTBEAT) + 1) & _M32
        self._put_u32(OFF_HEARTBEAT, v)
        self._last_beat = time.time()
        return v

    def keep_alive(self, every=0.25):
        """Beats when the last beat is `every` seconds old or more; call it from your own loop
        (no thread is started). Returns True when it beat."""
        if time.time() - self._last_beat >= every:
            self.beat()
            return True
        return False

    # ---- tags (version 3) ----
    def tags(self, segment, x, y, z, heading, speed, spare=0.0):
        """Writes the tag record under its seqlock (odd, fields, then a new even value) and
        returns the new tags_seq. Heading in degrees, speed in your units a second, spare
        the height above ground are the recommended meanings."""
        cur = self._u32(OFF_TAGS_SEQ)
        odd = (cur + 1) & _M32 if cur % 2 == 0 else (cur + 2) & _M32
        self._put_u32(OFF_TAGS_SEQ, odd)
        struct.pack_into("<Iffffff", self.mm, OFF_TAGS_SEQ + 4,
                         segment & _M32, x, y, z, heading, speed, spare)
        even = (odd + 1) & _M32
        self._put_u32(OFF_TAGS_SEQ, even)
        return even

    def tags_seen(self):
        """The tags_seq of the last tag record the layer took (0 until one is)."""
        return self._u32(OFF_TAGS_SEEN)

    # ---- frames ----
    def wait_frame(self, n=1, timeout=5.0):
        target = self.frames() + n
        end = time.time() + timeout
        while True:
            if self.frames() >= target:
                return True
            if time.time() >= end:
                return False
            time.sleep(0.002)

    # ---- screenshot ----
    def shot(self, path, timeout=10.0):
        raw = path.encode("utf-8")
        if len(raw) + 1 > SHOT_PATH_MAX:
            raise ValueError("path too long")
        self.mm[OFF_SHOT_PATH:OFF_SHOT_PATH + SHOT_PATH_MAX] = raw.ljust(SHOT_PATH_MAX, b"\0")
        req = (self._u32(OFF_SHOT_REQUEST) + 1) & _M32
        self._put_u32(OFF_SHOT_REQUEST, req)
        end = time.time() + timeout
        while self.shot_taken() != req:
            if time.time() >= end:
                return False
            time.sleep(0.005)
        while not os.path.exists(path):
            if time.time() >= end:
                return False
            time.sleep(0.02)
        return True


class _PinBatch:
    """Context manager: all changes become visible in one pins_seq change."""

    def __init__(self, remote):
        self.r = remote
        self.odd = None

    def __enter__(self):
        self.odd = self.r._pins_begin()
        return self

    def __exit__(self, *exc):
        self.r._pins_end(self.odd)
        return False

    def set(self, index, address, data, on=1):
        self.r._pin_write(index, address, data, on)

    def clear(self, index):
        self.r._pin_write(index, 0, b"", 0)


class _PatchBatch:
    """Context manager: all patch changes become visible in one patch_seq change."""

    def __init__(self, remote):
        self.r = remote
        self.odd = None

    def __enter__(self):
        self.r._need_patches()
        self.odd = self.r._patches_begin()
        return self

    def __exit__(self, *exc):
        self.r._patches_end(self.odd)
        return False

    def set(self, index, address, data):
        self.r._patch_write(index, address, data, 1)

    def clear(self, index):
        self.r._patch_write(index, 0, b"", 0)


def selftest():
    import random
    name = "vremote_selftest_%08x" % random.getrandbits(32)
    cl = Remote(name)
    lay = mmap.mmap(-1, SIZE, tagname=name, access=mmap.ACCESS_WRITE)
    up = struct.unpack_from
    pk = struct.pack_into
    checks = 0

    def check(cond, what):
        nonlocal checks
        if not cond:
            raise AssertionError(what)
        checks += 1
        print("ok  " + what)

    check(not cl.ready(), "fresh mapping is zero-filled, not ready")
    # layer's part
    pk("<IIII", lay, 0, 0x314D5256, 1, 4321, 4)
    pk("<QQ", lay, 0x28, 1 << 32, 1 << 37)
    check(lay[0:4] == b"VRM1", "magic bytes are VRM1")
    check(cl.ready() and cl.pid() == 4321, "ready and pid")
    check(cl.window() == (1 << 32, 1 << 37), "window")
    pk("<QQQ", lay, 0x10, 77, 1700000000123456, 999)
    check(cl.frames() == 77 and cl.frame_micros() == 1700000000123456 and cl.polls() == 999,
          "frames, frame_micros, polls")

    # pad write
    seq = cl.pad(2, buttons=A | B, lt=0.25, rt=0.5, lx=-1.0, ly=1.0, rx=0.125, ry=-0.5)
    seq0, mode, btn, lt, rt, lx, ly, rx, ry, res = up("<IIIffffffI", lay, 0x400 + 2 * 40)
    check(seq0 == seq and seq % 2 == 0 and seq != 0, "pad seq even and new")
    check((mode, btn) == (1, 12), "pad mode and buttons at literal offsets")
    check((lt, rt, lx, ly, rx, ry, res) == (0.25, 0.5, -1.0, 1.0, 0.125, -0.5, 0), "pad floats")
    check(up("<I", lay, 0x400)[0] == 0, "other slots untouched")
    s2 = cl.no_pad(2)
    check(s2 != seq and s2 % 2 == 0 and up("<II", lay, 0x400 + 80 + 4)[0] == 2, "no_pad mode 2")
    s3 = cl.real(2)
    check(up("<II", lay, 0x400 + 80)[0] == s3 and up("<I", lay, 0x400 + 80 + 4)[0] == 0, "real mode 0")

    # layer copies seq to pad_seen
    check(not cl.wait_seen(2, s3, 0.05), "wait_seen times out before the layer sees it")
    pk("<I", lay, 0x40 + 4 * 2, s3)
    check(up("<I", lay, 0x40 + 8)[0] == s3 and cl.pad_seen(2) == s3 and cl.wait_seen(2, s3, 0.5),
          "wait_seen after pad_seen set")

    # pins
    cl.set_pin(5, 0x1_2345_6789, b"\x01\x02\x03")
    pseq = up("<I", lay, 0xA00)[0]
    addr, ln, on = up("<QII", lay, 0xA40 + 5 * 80)
    check(pseq % 2 == 0 and pseq != 0, "pins_seq even after commit")
    check((addr, ln, on) == (0x1_2345_6789, 3, 1) and lay[0xA40 + 400 + 16:0xA40 + 400 + 19] == b"\x01\x02\x03",
          "pin entry at literal offsets")
    with cl.pins() as p:
        p.set(0, 1 << 33, bytes(range(64)))
        p.set(1, 1 << 34, b"\xff")
    check(up("<I", lay, 0xA00)[0] == ((pseq + 2) & _M32), "batch changes pins_seq once (one odd/even pair)")
    check(up("<QII", lay, 0xA40)[:3] == (1 << 33, 64, 1) and lay[0xA40 + 16:0xA40 + 80] == bytes(range(64)),
          "64-byte pin")
    cl.clear_pin(5)
    check(up("<QII", lay, 0xA40 + 400)[2] == 0, "clear_pin sets on=0")
    pk("<II", lay, 0x80 + 8 * 1, 1, 9)
    check(cl.pin_status(1) == (1, 9), "pin_status reads status and applied")
    cl.clear_pins()
    check(all(up("<I", lay, 0xA40 + 80 * i + 12)[0] == 0 for i in range(64)), "clear_pins")
    try:
        cl.set_pin(0, 1 << 33, b"")
        check(False, "empty pin rejected client side")
    except ValueError:
        check(True, "empty pin rejected client side")
    check(up("<I", lay, 0xA00)[0] % 2 == 0, "pins_seq even after a failed batch")

    # version 2 and patches
    try:
        cl.patch(0, 0x1_4000_0000, b"\x90")
        check(False, "patch on a version-1 layer raises")
    except RuntimeError:
        check(up("<I", lay, 0x1E40)[0] == 0 and up("<Q", lay, 0x1E80)[0] == 0,
              "patch on a version-1 layer raises and writes nothing")
    pk("<I", lay, 0x4, 2)
    check(cl.ready() and cl.version() == 2, "version 2 is ready")
    pk("<I", lay, 0x4, 4)
    check(not cl.ready(), "an unknown version is not ready")
    pk("<I", lay, 0x4, 2)
    cl.patch(3, 0x1_4000_1234, b"\x90\x90\x90")
    qseq = up("<I", lay, 0x1E40)[0]
    check(qseq % 2 == 0 and qseq != 0, "patch_seq even after commit")
    addr, ln, on = up("<QII", lay, 0x1E80 + 3 * 40)
    check((addr, ln, on) == (0x1_4000_1234, 3, 1)
          and lay[0x1E80 + 120 + 16:0x1E80 + 120 + 32] == b"\x90\x90\x90" + b"\0" * 13
          and lay[0x1E80 + 120 + 32:0x1E80 + 120 + 40] == b"\0" * 8,
          "patch entry at literal offsets")
    with cl.patches() as p:
        p.set(0, 0x1_4000_0000, bytes(range(16)))
        p.set(7, 0x1_4000_0010, b"\xc3")
    check(up("<I", lay, 0x1E40)[0] == ((qseq + 2) & _M32), "patch batch changes patch_seq once")
    check(up("<QII", lay, 0x1E80)[:3] == (0x1_4000_0000, 16, 1)
          and lay[0x1E80 + 16:0x1E80 + 32] == bytes(range(16)), "16-byte patch")
    check(up("<QII", lay, 0x1E80 + 7 * 40)[1:] == (1, 1) and lay[0x1E80 + 280 + 16] == 0xC3,
          "last entry ends before the reserved tags at 0x1FC0")
    check(0x1E80 + 8 * 40 == 0x1FC0 and lay[0x1FC0:0x2000] == b"\0" * 64, "tags area untouched")
    cl.unpatch(3)
    check(up("<QII", lay, 0x1E80 + 120)[1:] == (0, 0), "unpatch sets len 0 and on 0")
    for bad in (b"", b"\x90" * 17):
        try:
            cl.patch(0, 0x1_4000_0000, bad)
            check(False, "patch of %d bytes rejected client side" % len(bad))
        except ValueError:
            check(True, "patch of %d bytes rejected client side" % len(bad))
    check(up("<I", lay, 0x1E40)[0] % 2 == 0, "patch_seq even after a failed batch")
    pk("<IIIII", lay, 0x58, 1, 2, 3, 4, 0)
    pk("<I", lay, 0x58 + 4 * 7, 1)
    check([cl.patch_status(i) for i in range(8)] == [1, 2, 3, 4, 0, 0, 0, 1],
          "patch_status at 0x58, one u32 each")
    check(up("<I", lay, 0x80)[0] == 0, "patch_status ends before pin_status")

    # version 3 and tags
    pk("<I", lay, 0x4, 3)
    check(cl.ready() and cl.version() == 3, "version 3 is ready")
    t1 = cl.tags(7, 1.5, -2.0, 3.25, 90.0, 12.5, 1.75)
    tseq, seg, tx, ty, tz, th, ts, tsp = up("<IIffffff", lay, 0x1FC0)
    check(tseq == t1 and t1 % 2 == 0 and t1 != 0, "tags_seq even and new at 0x1FC0")
    check(seg == 7 and (tx, ty, tz, th, ts, tsp) == (1.5, -2.0, 3.25, 90.0, 12.5, 1.75),
          "segment at 0x1FC4, then x y z heading speed spare from 0x1FC8")
    check(lay[0x1FE0:0x2000] == b"\0" * 32, "tags leave 0x1FE0..0x2000 reserved")
    t2 = cl.tags(8, 0.0, 0.0, 0.0, 0.0, 0.0)
    check(t2 == (t1 + 2) & _M32 and up("<If", lay, 0x1FC4 + 0)[0] == 8
          and up("<f", lay, 0x1FDC)[0] == 0.0, "each record takes a new even seq; spare defaults to 0")
    pk("<I", lay, 0x1FC0, 5)
    t3 = cl.tags(9, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0)
    check(t3 == 8, "a record left odd (a writer that died mid-write) is finished with a new even seq")
    check(cl.tags_seen() == 0, "tags_seen starts at 0")
    pk("<I", lay, 0x78, t3)
    check(cl.tags_seen() == t3 and up("<I", lay, 0x7C)[0] == 0, "tags_seen at 0x078, 0x07C free")
    check(up("<I", lay, 0x58 + 4 * 7)[0] == 1, "tags_seen leaves the last patch_status")
    h0 = up("<I", lay, 0x1E44)[0]
    check(cl.beat() == h0 + 1 and up("<I", lay, 0x1E44)[0] == h0 + 1, "beat raises the heartbeat at 0x1E44")
    check(not cl.keep_alive(10.0) and up("<I", lay, 0x1E44)[0] == h0 + 1, "keep_alive waits its turn")
    check(cl.keep_alive(0.0) and up("<I", lay, 0x1E44)[0] == h0 + 2, "keep_alive beats when due")

    # frames
    check(not cl.wait_frame(1, 0.05), "wait_frame times out when frames are static")
    import threading

    def bump():
        time.sleep(0.05)
        pk("<Q", lay, 0x10, 79)
    t = threading.Thread(target=bump)
    t.start()
    check(cl.wait_frame(1, 2.0), "wait_frame sees frames advance")
    t.join()

    # shot
    tmp = os.path.join(os.environ.get("TEMP", "."), name + ".png")

    def layer_shot():
        while up("<I", lay, 0x600)[0] == up("<I", lay, 0x38)[0]:
            time.sleep(0.002)
        req = up("<I", lay, 0x600)[0]
        end = lay.find(b"\0", 0x608)
        got = bytes(lay[0x608:end]).decode("utf-8")
        with open(got, "wb") as f:
            f.write(b"png")
        pk("<I", lay, 0x38, req)
        layer_shot.got = got
    th = threading.Thread(target=layer_shot)
    th.start()
    ok = cl.shot(tmp, 5.0)
    th.join()
    check(ok and layer_shot.got == tmp and up("<I", lay, 0x600)[0] == 1, "shot writes path, raises request, waits for taken and file")
    check(lay[0x608 + len(tmp.encode()):0x608 + len(tmp.encode()) + 1] == b"\0", "shot path NUL-terminated")
    os.remove(tmp)

    lay.close()
    cl.close()
    print("selftest passed (%d checks)" % checks)


def _usage():
    print(__doc__)
    return 2


def main(argv):
    if len(argv) >= 2 and argv[1] == "selftest":
        selftest()
        return 0
    if len(argv) < 3:
        return _usage()
    r = Remote(argv[1])
    cmd = argv[2]
    if cmd == "status":
        print("ready        :", r.ready())
        print("pid          :", r.pid())
        print("frames       :", r.frames())
        print("frame_micros :", r.frame_micros())
        print("polls        :", r.polls())
        lo, hi = r.window()
        print("window       : 0x%x .. 0x%x" % (lo, hi))
        print("shot_taken   :", r.shot_taken())
        print("pad_seen     :", [r.pad_seen(i) for i in range(4)])
        for i in range(PIN_COUNT):
            st, ap = r.pin_status(i)
            if st or ap:
                print("pin %2d       : status %d applied %d" % (i, st, ap))
        print("version      :", r.version())
        print("heartbeat    :", r.heartbeat())
        if r.version() >= 2:
            for i in range(PATCH_COUNT):
                st = r.patch_status(i)
                if st:
                    print("patch %d      : status %d (%s)" % (i, st, PATCH_STATUS_NAMES.get(st, "?")))
        if r.version() >= 3:
            print("tags_seen    :", r.tags_seen())
        return 0
    if cmd == "press" and len(argv) >= 5:
        slot = int(argv[3])
        name = argv[4].upper()
        if name not in BUTTON_NAMES:
            print("unknown button; use one of:", " ".join(BUTTON_NAMES))
            return 2
        secs = float(argv[5]) if len(argv) > 5 else 0.1
        print("seen" if r.press(slot, BUTTON_NAMES[name], secs) else "timeout")
        return 0
    if cmd == "real" and len(argv) >= 4:
        s = r.real(int(argv[3]))
        print("seen" if r.wait_seen(int(argv[3]), s, 5.0) else "timeout")
        return 0
    if cmd == "shot" and len(argv) >= 4:
        path = os.path.abspath(argv[3])
        print("saved" if r.shot(path) else "timeout")
        return 0
    return _usage()


if __name__ == "__main__":
    sys.exit(main(sys.argv))
