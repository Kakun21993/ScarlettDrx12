"""cam-hover.py: holds the character in the air (foot.hover_pinned, pins 0-7 on=3) along the motion described in
cam-target.json {"p0":[x,y,z], "p1":[x,y,z], "t0": unix, "dur": s} (p0 before t0, p1 after t0+dur, straight line between).
Re-reads the file when it changes. Stops when cam-hover.stop exists or after 1500 s. Pins are refreshed at most every
50 ms (outside writes every 5 ms); camera tests use pins 16 and up. Logs body presence every 5 s.
(ours, 2026-12-01)
  Path points with "show" columns (cam-bench.py with KIT_CHAR_FWD): [t, x, y, z, sx, sy, sz]: the physics body is
  carried at x, y, z (high: its in-air mode needs nothing within ~15 m below) while the character's drawn rows (P+0x70,
  O+0x80, pins 0-1) are held at sx, sy, sz (ahead of the camera, in view).
  KIT_GOD=1: health held full every tick (god.py).
  cam-hover.override.json (experiments only, normally absent): {"events": [{"from": unix, "to": unix, "mode": M}]},
  M = "low" (every row, the body's too, at the show point), "high" (no show point) or "pause" (no writes, pins 0-7 cleared)."""
import json, os, sys, time
import numpy as np
import foot as ft
import noclip as n

HERE = os.path.dirname(os.path.abspath(__file__))
TF, STOP = os.path.join(HERE, 'cam-target.json'), os.path.join(HERE, 'cam-hover.stop')
OVR = os.path.join(HERE, 'cam-hover.override.json')
if os.path.exists(STOP):
    os.remove(STOP)
h, pid = n.open_game()
b, P, O, B = ft.objs(h)
pins = ft.Pins()
print(f'hover: P {P:#x} O {O:#x} pins {"ON" if pins.r else "off"}', flush=True)
god = None
if os.environ.get('KIT_GOD') == '1':
    try:
        import god as gm
        god = gm.God(h, pins.r)
        print(f'god: {god.describe()}', flush=True)
    except Exception as e:
        print(f'god: OFF ({e})', flush=True)
mt, tg, omt, ovr = None, None, None, []
began, last_pin, last_log, nb, nt = time.time(), 0.0, 0.0, 0, 0
mode_was, body_was, pre = None, None, float('nan')


class NoPins:
    r = None
    def update(self, *a): pass


nop = NoPins()
while time.time() - began < 3600 and not os.path.exists(STOP):
    try:
        m = os.path.getmtime(TF)
        if m != mt:
            tg = json.load(open(TF)); mt = m
            tg['p0'], tg['p1'] = np.array(tg['p0'], float), np.array(tg['p1'], float)
            print(f'{time.time() - began:7.1f} s target {tg["p0"].round(1).tolist()} -> {tg["p1"].round(1).tolist()} at {tg["t0"]:.2f} for {tg["dur"]} s'
                  + (f' path of {len(tg["path"])} points' if tg.get('path') else '')
                  + (' with show points' if tg.get('path') and len(tg['path'][0]) >= 7 else ''), flush=True)
    except (OSError, ValueError):
        pass
    try:
        m = os.path.getmtime(OVR)
        if m != omt:
            omt = m; ovr = json.load(open(OVR)).get('events', [])
            print(f'{time.time() - began:7.1f} s override events: {ovr}', flush=True)
    except (OSError, ValueError):
        ovr = []
    if god:
        try:
            god.tick()
        except Exception as e:
            print('god error', e, flush=True)
    if tg is None:
        time.sleep(0.05); continue
    now = time.time()
    show = None
    if tg.get('path'):                      # [[unix t, x, y, z (, sx, sy, sz)], ...]: piecewise linear, held at both ends
        pa = np.asarray(tg['path'], float)
        tgt = np.array([np.interp(now, pa[:, 0], pa[:, j]) for j in (1, 2, 3)])
        if pa.shape[1] >= 7:
            show = np.array([np.interp(now, pa[:, 0], pa[:, j]) for j in (4, 5, 6)])
        j = int(np.searchsorted(pa[:, 0], now))
        vel = (pa[j, 1:4] - pa[j - 1, 1:4]) / max(1e-3, pa[j, 0] - pa[j - 1, 0]) if 0 < j < len(pa) else np.zeros(3)
    else:
        k = (now - tg['t0']) / tg['dur'] if tg['dur'] > 0 else 1.0
        if 0 <= k <= 1 and tg['dur'] > 0:
            vel = (tg['p1'] - tg['p0']) / tg['dur']
        else:
            vel = np.zeros(3)
        tgt = tg['p0'] + (tg['p1'] - tg['p0']) * min(1.0, max(0.0, k))
    mode = 'show' if show is not None else 'high'
    for e in ovr:
        if e.get('from', 0) <= now < e.get('to', 0):
            mode = e.get('mode', mode)
    if mode in ('low', 'show') and show is None:
        mode = 'high'
    if mode != mode_was:
        print(f'{now - began:7.1f} s mode {mode}', flush=True)
        if mode == 'pause' and pins.r:
            with pins.r.pins() as p:
                for i in range(8):
                    p.clear(i)
            pins.body = 0
        mode_was = mode
    if mode == 'pause':
        time.sleep(0.02); continue
    use = pins if now - last_pin >= 0.05 else nop
    if use is pins:
        last_pin = now
    try:
        _, P, O, _ = ft.objs(h)
        if mode == 'low':
            tgt = show
        Bn, pre = ft.hover_pinned(h, P, O, tgt, vel, 0.5 if np.abs(vel[2]) < 0.1 else 0.0, use, show if mode == 'show' else None)
    except Exception as e:
        print('hover error', e, flush=True); time.sleep(0.2); continue
    if bool(Bn) != body_was:
        print(f'{now - began:7.1f} s body {"present" if Bn else "GONE"} (mode {mode}, pre z {pre:.2f})', flush=True)
        body_was = bool(Bn)
    nt += 1; nb += 1 if Bn else 0
    if now - last_log >= 5:
        last_log = now
        print(f'{now - began:7.1f} s body {nb / max(1, nt) * 100:5.1f}% (last 5 s) pre z {pre:7.2f} tgt {tgt.round(1).tolist()} cam {ft.cam(h).round(2).tolist()}'
              + (f' show {show.round(1).tolist()}' if show is not None else '') + (f' {god.status()}' if god else ''), flush=True)
        nb = nt = 0
    time.sleep(float(os.environ.get('KIT_HOVER_SLEEP') or 0.005))   # ours: reading the game's memory from outside 200 times a second blocks the game's own memory calls
print('hover: stopping (pins 0-7 cleared)' + (f'; {god.status()}' if god else ''), flush=True)
if pins.r:
    with pins.r.pins() as p:
        for i in range(8):
            p.clear(i)
if god:
    god.off()
