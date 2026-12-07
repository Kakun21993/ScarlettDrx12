r"""cam-bench.py ROUTE [--shots PREFIX] [--record CSV]: flies the free CAMERA along a route file (routes\cam-city.txt), the
benchmark of bench.ps1's default. Needs the game started with DARNER_REMOTE (tools\remote-name.txt) and cam-hover.py
running (it carries the character; this script writes cam-target.json: the character 90 m above the camera's x, y).
  1. pins the camera (camfly.py: debug director D made the rendering director) at the route's first point at once, and
     waits until the character's physics body has been present 2 s (at most 60 s);
  2. route clock T0 (printed as PATH START <unix>); every presented frame: camera pins, tags(segment, x, y, z, heading,
     speed, spare = height over the street), checks (rendered director = D, body present, camera read-back);
  3. pictures (--shots PREFIX): at the route's "# shots:" seconds, PREFIX-NNNs.png (+ -s.png 320 wide); the Present numbers
     each picture spanned go to <record>.shots.txt (--record) so bench-report.py can leave those frames out;
  4. camera released (D's fields back), then the summary and RESULT: / CLEAN lines. Exit 0 clean, 3 not clean.
Route lines: SECONDS X Y Z [OVER] (camera position; OVER = its height over the street, the spare tag); "# part: NAME FROM TO" -> segment 1, 2, ...; "# over-street: M" -> spare.
Heading: the direction of travel, eased by a 1.5 s circular average (turns swing over 1.5-2 s), normalised to -180..180."""
import json, os, re, sys, threading, time
import numpy as np
import noclip as n, foot as ft, camfly, vremote

HERE = os.path.dirname(os.path.abspath(__file__))
CHAR_Z = float(os.environ.get('KIT_CHAR_Z') or 90.0)   # ours: KIT_CHAR_Z lowers the character so people spawn near the camera
EASE = 0.75          # half-width (s) of the heading average
DT = 0.02


def read_route(path):
    keys, parts, shots, over = [], [], [], 8.0
    for line in open(path):
        if re.match(r'^\s*\d', line):
            v = [float(x) for x in line.split('#')[0].split()[:5]]
            keys.append(v if len(v) == 5 else v + [None])
        m = re.match(r'^\s*#\s*part:\s*(\S+)\s+([\d.]+)\s+([\d.]+)', line)
        if m:
            parts.append((m.group(1), float(m.group(2)), float(m.group(3))))
        m = re.match(r'^\s*#\s*shots:(.*)', line)
        if m:
            shots = [float(x) for x in re.findall(r'[\d.]+', m.group(1))]
        m = re.match(r'^\s*#\s*over-street:\s*([\d.]+)', line)
        if m:
            over = float(m.group(1))
    keys = [k if k[4] is not None else k[:4] + [over] for k in keys]          # 5th column: height over the street
    return np.array(keys, float), parts, shots, over


class Route:
    def __init__(self, keys, parts, over):
        self.k, self.parts, self.over = keys, parts, over
        self.end = float(keys[-1, 0])
        self.t = np.arange(0.0, self.end + DT, DT)
        self.p = np.stack([np.interp(self.t, keys[:, 0], keys[:, j]) for j in (1, 2, 3)], 1)
        v = np.gradient(self.p[:, :2], DT, axis=0)
        self.speed = np.hypot(v[:, 0], v[:, 1])
        ang = np.arctan2(v[:, 1], v[:, 0])
        moving = self.speed > 0.05
        idx = np.where(moving, np.arange(len(ang)), -1)          # holds take the heading of the nearest moving sample
        first = int(np.argmax(moving))
        idx = np.maximum.accumulate(idx); idx[idx < 0] = first
        ang = ang[idx]
        w = int(EASE / DT)
        c, s = np.cos(ang), np.sin(ang)
        ker = np.ones(2 * w + 1)
        cs = np.convolve(np.pad(c, w, mode='edge'), ker, 'valid'); ss = np.convolve(np.pad(s, w, mode='edge'), ker, 'valid')
        self.hd = np.degrees(np.arctan2(ss, cs))

    def at(self, t):
        t = min(max(t, 0.0), self.end)
        i = min(int(round(t / DT)), len(self.t) - 1)
        pos = np.array([np.interp(t, self.k[:, 0], self.k[:, j]) for j in (1, 2, 3)])
        self.last_over = float(np.interp(t, self.k[:, 0], self.k[:, 4]))
        return pos, float(self.hd[i]), float(self.speed[i])

    def segment(self, t):
        for k, (_, a, b) in enumerate(self.parts, 1):
            if a <= t < b:
                return k
        return 0


def main():
    route_file = sys.argv[1]
    prefix = sys.argv[sys.argv.index('--shots') + 1] if '--shots' in sys.argv else None
    record = sys.argv[sys.argv.index('--record') + 1] if '--record' in sys.argv else None
    keys, parts, shots, over = read_route(route_file)
    rt = Route(keys, parts, over)
    if '--shot-at' in sys.argv:                       # bench.ps1 -ShotAt: these route seconds instead of the file's
        shots = [float(x) for x in sys.argv[sys.argv.index('--shot-at') + 1].split(',') if x.strip()]
    h, pid = n.open_game(); base = n.image_base(h)
    R = vremote.Remote(open(os.path.join(HERE, 'remote-name.txt')).read().strip())
    if not R.ready() or R.pid() != pid:
        print('FAILED: the remote block is not ready for this game'); return 2
    cam = camfly.Cam(h, base, R)
    p0, h0, _ = rt.at(0.0)
    tags_on = True

    def tag(seg, pos, hdg, spd):
        nonlocal tags_on
        if tags_on:
            try:
                R.tags(seg, float(pos[0]), float(pos[1]), float(pos[2]), float((hdg + 180.0) % 360.0 - 180.0), float(spd), float(rt.last_over))
            except Exception as e:
                print(f'tags: off ({e})', flush=True); tags_on = False

    # 1. camera at the start at once; wait for the character's body (cam-hover.py carries him to 90 m over the start)
    began, since = time.time(), None
    while time.time() - began < 60:
        cam.put(p0, h0); tag(0, p0, h0, 0.0); R.wait_frame(1, 0.5)
        _, P, O, B = ft.objs(h)
        me = n.world_of(h, P + 0x70) if P else np.full(3, np.nan)
        ok = bool(B) and np.isfinite(me).all() and np.hypot(*(me[:2] - p0[:2])) < 5 and abs(me[2] - CHAR_Z) < 3
        since = (since or time.time()) if ok else None
        if since and time.time() - since >= 2.0:
            break
    print(f'CAMERA AT START after {time.time() - began:.1f} s: rendered=D {cam.rendered()}, pins {cam.pin_status()}, '
          f'character body held {0 if since is None else time.time() - since:.1f} s at 90 m over the start', flush=True)
    if since is None:
        cam.release(); print('RESULT: NOT started: the character was not held over the start'); return 3
    T0 = time.time() + 0.3
    _dz = os.environ.get('KIT_CHAR_DZ')   # ours: the character this many metres above the CAMERA (follows it over bridges)
    path = [[T0 + float(t), *rt.at(float(t))[0][:2], (float(rt.at(float(t))[0][2]) + float(_dz)) if _dz else CHAR_Z] for t in np.arange(0.0, rt.end + 0.5, 0.5)]
    # ours (2026-12-01): KIT_CHAR_FWD = M metres: the character is DRAWN (cam-hover.py show columns: P/O rows) M m ahead of
    # the camera along its heading and KIT_CHAR_SHOW_DZ (default -1.5) m from its height, i.e. mid-screen, a little low;
    # his physics body stays at the path's z above (in-air mode). Unset: no show columns, as before.
    _fwd = os.environ.get('KIT_CHAR_FWD')
    if _fwd and float(_fwd) != 0:
        _sdz = float(os.environ.get('KIT_CHAR_SHOW_DZ') or -1.5)
        for q in path:
            cp, chd, _ = rt.at(q[0] - T0)
            q += [cp[0] + float(_fwd) * np.cos(np.radians(chd)), cp[1] + float(_fwd) * np.sin(np.radians(chd)), cp[2] + _sdz]
    tg = {'p0': path[0][1:], 'p1': path[-1][1:], 't0': T0, 'dur': rt.end, 'path': path}
    tmp = os.path.join(HERE, 'cam-target.json.tmp'); json.dump(tg, open(tmp, 'w')); os.replace(tmp, os.path.join(HERE, 'cam-target.json'))
    while time.time() < T0:
        cam.put(p0, h0); tag(0, p0, h0, 0.0); R.wait_frame(1, 0.5)
    print(f'PATH START {T0:.3f}', flush=True)
    made, marks = [], []

    def shooter():
        for s in shots:
            while time.time() < T0 + s:
                time.sleep(0.01)
            f = f'{prefix}-{int(round(s)):03d}s.png'
            a = R.frames()
            ok = R.shot(f, 15)
            b = R.frames()
            marks.append((a, b, s))
            if ok:
                made.append(os.path.basename(f))
                try:
                    from PIL import Image
                    im = Image.open(f); im.convert('RGB').resize((320, int(320 * im.height / im.width))).save(f[:-4] + '-s.png')
                except Exception as e:
                    print(f'picture copy failed: {e}', flush=True)
    th = None
    if prefix and shots:
        th = threading.Thread(target=shooter, daemon=True); th.start()
    track = []          # t, frames, seg, px, py, pz, hd, rendered, body, camx, camy, camz, charx, chary, charz
    first_part = min([a for _, a, _ in parts], default=0.0)
    pos, hdg = p0, h0
    try:
        while True:
            t = time.time() - T0
            last = t >= rt.end
            pos, hdg, spd = rt.at(t)
            seg = rt.segment(t)
            cam.put(pos, hdg); tag(seg, pos, hdg, spd)
            R.wait_frame(1, 0.5)
            _, P, O, B = ft.objs(h)
            c = cam.readback()
            me = n.world_of(h, P + 0x70) if P else np.full(3, np.nan)
            track.append((t, R.frames(), seg, *pos, hdg, 1.0 if cam.rendered() else 0.0, 1.0 if B else 0.0, *c, *me))
            if last:
                break
        if th:
            th.join(20)
        end_hold = time.time()
        while time.time() - end_hold < 0.5:        # half a second more at the last point, for the read-back
            cam.put(pos, hdg); tag(0, pos, hdg, 0.0); R.wait_frame(1, 0.5)
        cend = cam.readback()
    finally:
        back = cam.release()
        tag(0, pos, 0.0, 0.0)
    a = np.array(track)
    if record and marks:
        with open(record + '.shots.txt', 'w') as f:
            f.write('# present_from present_to route_s: frames a picture was taken on (the layer read the frame back)\n')
            for x, y, s in marks:
                f.write(f'{x} {y + 1} {s:.0f}\n')
    os.makedirs(os.path.join(HERE, 'drives'), exist_ok=True)
    np.savetxt(os.path.join(HERE, 'drives', time.strftime('cam-%Y%m%d-%H%M%S.csv')), a, delimiter=',', fmt='%.4f',
               header='t,frames,seg,px,py,pz,heading,rendered,body,camx,camy,camz,charx,chary,charz', comments='')
    w = a[a[:, 0] >= first_part]
    dfr = np.diff(a[:, 1]); step = np.hypot(np.diff(a[:, 3]), np.diff(a[:, 4])) / np.maximum(dfr, 1)
    mv = step[step > 0.02]
    follow = np.hypot(a[:, 9] - a[:, 3], a[:, 10] - a[:, 4])
    charoff = np.hypot(a[:, 12] - a[:, 3], a[:, 13] - a[:, 4])
    endpt = keys[-1, 1:4]
    rend = a[:, 7].mean(); body = w[:, 8].mean() if len(w) else 0.0
    end_err = float(np.linalg.norm(a[-1, 3:6] - endpt)); cam_err = float(np.linalg.norm(cend - endpt))
    print(f'CAMERA: {len(a)} updates over {a[-1, 1] - a[0, 1]:.0f} presented frames in {a[-1, 0]:.1f} s; frames between updates '
          f'{np.bincount(dfr.astype(int)).tolist()[:8]}; moving step per frame median {np.median(mv):.2f} m p95 {np.percentile(mv, 95):.2f} max {mv.max():.2f}; '
          f'D frame read back from the pinned place median {np.median(follow):.2f} m p99 {np.percentile(follow, 99):.2f} m', flush=True)
    print(f'CHARACTER: body present {100 * body:.1f}% of updates from {first_part:.0f} s; z median {np.nanmedian(a[:, 14]):.1f}; '
          f'horizontal distance from the camera median {np.nanmedian(charoff):.1f} m p95 {np.nanpercentile(charoff, 95):.1f} m', flush=True)
    print(f'pictures: {", ".join(made) if made else "(none)"}; camera released, D fields back: {back}', flush=True)
    ok = rend == 1.0 and body == 1.0 and end_err < 0.1 and np.isfinite(cam_err) and cam_err < 2.0
    print(f'clean check: rendered director = D on {100 * rend:.1f}% of updates (need 100); body {100 * body:.1f}% from the first part (need 100); '
          f'route end: last pinned point {end_err:.2f} m from the route end (need < 0.1), camera read-back {cam_err:.2f} m (need < 2)', flush=True)
    print('RESULT:', 'camera route flown, clean' if ok else 'NOT clean (see clean check)', flush=True)
    return 0 if ok else 3


if __name__ == '__main__':
    sys.exit(main() or 0)
