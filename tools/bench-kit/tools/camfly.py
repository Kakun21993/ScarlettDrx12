"""camfly.py: the free camera through the emptied debug director D = [img+0x98c1488] (round 3, cam-carrier.py), as a small
library for the camera benchmark and its tests.
  Cam(h, base, R)       finds D, keeps its +0x258 bytes for the release, reads the frame template at img+0xA02CF40
  cam.put(pos, heading, pitch)   pins (on=3) D+0x258 = 1, D+0x25d/+0x25e = 0, and both frames (D+0x20, D+0x180, 0xb0 bytes
                        each: right, forward, up rows, then the position in cell form: x, y in the 32 m cell, z, cell ints)
  cam.rendered()        True when the rendered-director pointer [img+0x98c14e8] is D
  cam.release()         clears pins 16-23 and writes D's +0x258..+0x25f back
Pins 16-23 are the camera's; 0-7 are the character's (foot.Pins, cam-hover.py)."""
import struct
import numpy as np
import noclip as n
import foot as ft

D_PTR, RENDERED_PTR, FRAME_TEMPLATE, D_VTABLE = 0x98c1488, 0x98c14e8, 0xA02CF40, 0x65b1c60
# Depth of field (blur-test.py, 2026-11-30 23:48, camshots\blur-d1-sheet.png): the frame's floats at +0x70 (focus distance,
# 11 m with the character on the ground, 6.9 while he skydives) and +0x74 (1.13 on the ground, 3.41 skydiving; larger =
# less blur) drive the game's depth of field. The template copied with the character on the ground blurred everything
# beyond a few metres; focus 500 m or +0x74 = 0 each made it sharp. Every frame we pin gets these neutral values.
DOF_NEUTRAL = {0x70: 500.0, 0x74: 0.0}


def rows(heading, pitch=-3.0):
    a, e = np.radians(heading), np.radians(pitch)
    f = np.array([np.cos(e) * np.cos(a), np.cos(e) * np.sin(a), np.sin(e)])
    r = np.array([np.sin(a), -np.cos(a), 0.0])
    return r, f, np.cross(r, f)


class Cam:
    def __init__(self, h, base, R):
        self.h, self.base, self.R = h, base, R
        self.D = n.pointer(h, base + D_PTR)
        if n.pointer(h, self.D) - base != D_VTABLE:
            raise RuntimeError(f'D {self.D:#x} vtable img+{n.pointer(h, self.D) - base:#x} is not the emptied debug director')
        self.st0 = bytes(ft.raw(h, self.D + 0x258, 8))
        self.fr = bytes(ft.raw(h, base + FRAME_TEMPLATE, 0xb0))

    def frame(self, pos, heading, pitch=-3.0):
        fb = bytearray(self.fr)
        for k, row in enumerate(rows(heading, pitch)):
            struct.pack_into('<3f', fb, 16 * k, *row)
        cx, cy = round(pos[0] / n.CELL), round(pos[1] / n.CELL)
        struct.pack_into('<3f', fb, 0x30, pos[0] - cx * n.CELL, pos[1] - cy * n.CELL, pos[2])
        struct.pack_into('<2h', fb, 0x3c, cx, cy)
        for off, v in DOF_NEUTRAL.items():
            struct.pack_into('<f', fb, off, v)
        return bytes(fb)

    def put(self, pos, heading, pitch=-3.0):
        fb = self.frame(pos, heading, pitch)
        with self.R.pins() as pb:
            for j, off in enumerate((0x20, 0x180)):
                for k, (a0, a1) in enumerate(((0, 64), (64, 128), (128, 0xb0))):
                    pb.set(16 + 3 * j + k, self.D + off + a0, fb[a0:a1], on=3)
            pb.set(22, self.D + 0x258, struct.pack('<i', 1), on=3)
            pb.set(23, self.D + 0x25d, b'\0\0', on=3)

    def rendered(self):
        return n.pointer(self.h, self.base + RENDERED_PTR) == self.D

    def pin_status(self):
        return [self.R.pin_status(i)[0] for i in range(16, 24)]

    def release(self):
        with self.R.pins() as pb:
            for i in range(16, 24):
                pb.clear(i)
        self.R.wait_frame(3, 1.0)
        ft.wr(self.h, self.D + 0x258, self.st0[:8])
        return bytes(ft.raw(self.h, self.D + 0x258, 8)) == self.st0[:8]


def _readback(self):
    """World position held in D's first frame (D+0x20+0x30, cell form) as the game has it now (read from outside)."""
    return n.world_of(self.h, self.D + 0x50)


Cam.readback = _readback
