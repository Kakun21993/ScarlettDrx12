"""noclip.py: move what the player controls in the running game (the car, when the player sits in one).

  python noclip.py where                     its position, and what the camera says
  python noclip.py move DX DY DZ [--hold S]  put it that far from where it is (metres; Z is up)
  python noclip.py goto X Y Z [--hold S]     put it at that world position
  python noclip.py fly DX DY DZ SECONDS [--hold S]   glide that far over that many seconds
  python noclip.py path FILE                 glide along a file of lines "SECONDS X Y Z" (world positions)

--hold S keeps writing the last position for S more seconds (for example while the ground there loads).
After the writes stop it reads the position back three times over 6 seconds, from places it did not write.

It reads and writes the game's memory from outside (the game runs inside darner.exe); no search is needed:
the places are found from a pointer in the title's image each time. Use the Python that has numpy.
(find / near / master / auto are the earlier search for world-coordinate copies; writing those moves nothing.)
"""
import ctypes
import ctypes.wintypes as wt
import json
import os
import subprocess
import sys
import time

import numpy as np

HERE = os.path.dirname(os.path.abspath(__file__))
STATE = os.path.join(HERE, 'noclip-state.json')
SNAP = os.path.join(HERE, 'noclip-snapshot.bin')
LO, HI = 0x1_0000_0000, 0x20_0000_0000      # the window the title's own memory lives in
CHUNK = 32 << 20
BLOCK = 1 << 16

k32 = ctypes.WinDLL('kernel32', use_last_error=True)


class MBI(ctypes.Structure):
    _fields_ = [('BaseAddress', ctypes.c_void_p), ('AllocationBase', ctypes.c_void_p), ('AllocationProtect', wt.DWORD),
                ('PartitionId', wt.WORD), ('RegionSize', ctypes.c_size_t), ('State', wt.DWORD), ('Protect', wt.DWORD),
                ('Type', wt.DWORD)]


k32.OpenProcess.restype = wt.HANDLE
k32.OpenProcess.argtypes = [wt.DWORD, wt.BOOL, wt.DWORD]
k32.VirtualQueryEx.restype = ctypes.c_size_t
k32.VirtualQueryEx.argtypes = [wt.HANDLE, ctypes.c_void_p, ctypes.POINTER(MBI), ctypes.c_size_t]
k32.ReadProcessMemory.restype = wt.BOOL
k32.ReadProcessMemory.argtypes = [wt.HANDLE, ctypes.c_void_p, ctypes.c_void_p, ctypes.c_size_t, ctypes.POINTER(ctypes.c_size_t)]
k32.WriteProcessMemory.restype = wt.BOOL
k32.WriteProcessMemory.argtypes = [wt.HANDLE, ctypes.c_void_p, ctypes.c_void_p, ctypes.c_size_t, ctypes.POINTER(ctypes.c_size_t)]


def game_pid():
    cmd = ("Get-CimInstance Win32_Process -Filter \"Name='darner.exe'\" | Where-Object { $_.CommandLine -notmatch "
           "'\\s(warm|preload|shaders)(\\s|$)' } | Select-Object -First 1 -ExpandProperty ProcessId")
    out = subprocess.run(['powershell', '-NoProfile', '-Command', cmd], capture_output=True, text=True).stdout.strip()
    if not out:
        sys.exit('the game is not running')
    return int(out)


def open_game():
    pid = game_pid()
    h = k32.OpenProcess(0x0010 | 0x0020 | 0x0008 | 0x0400, False, pid)      # VM_READ | VM_WRITE | VM_OPERATION | QUERY
    if not h:
        sys.exit(f'cannot open the game process {pid}: error {ctypes.get_last_error()}')
    return h, pid


def regions(h):
    """Committed, writable, private memory of the title: (base, size)."""
    addr, m = LO, MBI()
    while addr < HI and k32.VirtualQueryEx(h, ctypes.c_void_p(addr), ctypes.byref(m), ctypes.sizeof(m)):
        base, size = m.BaseAddress or 0, m.RegionSize
        if m.State == 0x1000 and m.Type == 0x20000 and (m.Protect & 0xFF) in (0x04, 0x40) and not m.Protect & 0x100:
            yield base, size
        addr = base + size


def read(h, addr, buf, n):
    got = ctypes.c_size_t(0)
    return bool(k32.ReadProcessMemory(h, ctypes.c_void_p(addr), buf.ctypes.data_as(ctypes.c_void_p), n, ctypes.byref(got))) and got.value == n


def write_floats(h, addr, floats):
    data = (ctypes.c_float * len(floats))(*floats)
    return bool(k32.WriteProcessMemory(h, ctypes.c_void_p(addr), data, 4 * len(floats), None))


def values(h, addrs):
    """The three floats at each address (sorted addresses); NaN where unreadable. One read per 64 KiB block."""
    out = np.full((len(addrs), 3), np.nan, dtype=np.float32)
    if not len(addrs):
        return out
    blocks = addrs >> np.uint64(16)
    starts = np.flatnonzero(np.r_[True, blocks[1:] != blocks[:-1]])
    ends = np.r_[starts[1:], len(addrs)]
    buf = np.empty(BLOCK + 16, dtype=np.uint8)       # (a triple may run over the block's end)
    floats = buf.view(np.float32)
    for s, e in zip(starts, ends):
        base = int(blocks[s]) << 16
        if not read(h, base, buf, BLOCK + 16):
            floats[-4:] = np.nan
            if not read(h, base, buf, BLOCK):
                continue
        at = ((addrs[s:e] - np.uint64(base)) >> np.uint64(2)).astype(np.int64)
        out[s:e, 0], out[s:e, 1], out[s:e, 2] = floats[at], floats[at + 1], floats[at + 2]
    return out


def centre(h, copies):
    return np.nanmedian(values(h, copies), axis=0).astype(np.float64)


def moving_triples(h):
    """Two looks at all of the title's memory: 16-byte aligned x,y,z that moved between them."""
    regs = list(regions(h))
    print(f'{len(regs)} regions, {sum(s for _, s in regs) / 2**30:.1f} GB of the title\'s writable memory')
    buf = np.empty(CHUNK, dtype=np.uint8)
    began, index, off = time.time(), [], 0
    with open(SNAP, 'wb') as f:
        for base, size in regs:
            for a in range(base, base + size, CHUNK):
                n = min(CHUNK, base + size - a) & ~15
                if n and read(h, a, buf, n):
                    f.write(memoryview(buf)[:n])
                    index.append((a, n, off))
                    off += n
    print(f'first look: {off / 2**30:.1f} GB in {time.time() - began:.0f} s')
    began, found = time.time(), []
    with open(SNAP, 'rb') as f, np.errstate(all='ignore'):
        for a, n, off in index:
            if not read(h, a, buf, n):
                continue
            new = buf[:n].view(np.float32).reshape(-1, 4)[:, :3]
            f.seek(off)
            old = np.frombuffer(f.read(n), dtype=np.float32).reshape(-1, 4)[:, :3]
            ok = (np.isfinite(new) & (np.abs(new) < 30000) & np.isfinite(old) & (np.abs(old) < 30000)).all(axis=1)
            d = np.abs(new - old)
            moved = ((d > 0.02) & (d < 3000)).sum(axis=1) >= 2
            far = np.abs(new[:, :2]).max(axis=1) > 3                       # not a direction or a rotation row
            hit = np.flatnonzero(ok & moved & far)
            if len(hit):
                found.append(np.uint64(a) + hit.astype(np.uint64) * np.uint64(16))
    try:
        os.remove(SNAP)
    except OSError:
        pass
    addrs = np.sort(np.concatenate(found)) if found else np.empty(0, dtype=np.uint64)
    print(f'second look: {len(addrs)} moving x,y,z triples in {time.time() - began:.0f} s')
    return addrs[:3_000_000]


def find(pick=None):
    h, pid = open_game()
    print('game pid', pid)
    addrs = moving_triples(h)
    if not len(addrs):
        sys.exit('nothing moved between the two looks: keep the player moving and find again')
    # Follow them: a position moves smoothly and never jumps.
    prev = values(h, addrs)
    move, path = np.zeros(len(addrs), dtype=np.int32), np.zeros(len(addrs))
    for i in range(20):
        time.sleep(0.5)
        cur = values(h, addrs)
        with np.errstate(all='ignore'):
            dist = np.sqrt(((cur - prev).astype(np.float64) ** 2).sum(axis=1))
            keep = np.isfinite(cur).all(axis=1) & (np.abs(cur) < 30000).all(axis=1) & (dist <= 120)
        move, path, addrs, prev = move[keep] + (dist[keep] > 0.005), path[keep] + dist[keep], addrs[keep], cur[keep]
    good = move >= 3
    addrs, prev, path = addrs[good], prev[good], path[good]
    # The position kept in the most places is the player's (with what it sits in, and the camera).
    keys = np.round(prev.astype(np.float64) / 8).astype(np.int64)           # 8 m cells
    cells, counts = np.unique(keys, axis=0, return_counts=True)
    # (Not the cells at the origin: small numbers that change are everywhere, and "near the origin" matched
    # half of memory: 6.5 GB of this script's own memory, with the PC out of RAM.)
    away = (np.abs(cells[:, :2]) * 8).max(axis=1) > 50
    cells, counts = cells[away], counts[away]
    if not len(cells):
        sys.exit('no moving position away from the origin: keep the player moving and find again')
    order = np.argsort(-counts)[:8]
    for n, i in enumerate(order):
        print(f'  candidate {n}: {counts[i]:5} places around {(cells[i] * 8).tolist()}')
    c = (cells[order[pick or 0]] * 8).astype(np.float64)
    copies = addrs[np.linalg.norm(prev - c, axis=1) < 30]
    print(f'taking candidate {pick or 0}: {len(copies)} places follow it')
    followers(h, pid, copies)


def followers(h, pid, copies):
    """Every place near the player, on any 4-byte boundary, that stays with it while it moves 60 m."""
    sample = copies[::max(1, len(copies) // 200)]
    buf = np.empty(CHUNK, dtype=np.uint8)
    found = []
    with np.errstate(all='ignore'):
        for base, size in regions(h):
            for a in range(base, base + size, CHUNK):
                n = min(CHUNK, base + size - a) & ~15
                if not n or not read(h, a, buf, n):
                    continue
                p = centre(h, sample).astype(np.float32)
                f = buf[:n].view(np.float32)
                hit = np.flatnonzero((np.abs(f[:-2] - p[0]) < 60) & (np.abs(f[1:-1] - p[1]) < 60) & (np.abs(f[2:] - p[2]) < 25))
                if 0 < len(hit) <= 200_000:
                    found.append(np.uint64(a) + hit.astype(np.uint64) * np.uint64(4))
    if not found:
        sys.exit('no place holds a position near it')
    near = np.sort(np.concatenate(found))
    print(f'{len(near)} places hold a position near it; keeping those that stay with it while it moves 60 m')
    c0, went, began = centre(h, sample), 0.0, time.time()
    while went < 60 and time.time() - began < 90:
        time.sleep(0.4)
        before = centre(h, sample)
        v = values(h, near)
        after = centre(h, sample)
        with np.errstate(all='ignore'):                                    # (read between the two looks at the player)
            keep = np.minimum(np.linalg.norm(v - before, axis=1), np.linalg.norm(v - after, axis=1)) < 20
        near = near[keep]
        went = float(np.linalg.norm(after - c0))
    if went < 60:
        print(f'  the player moved only {went:.0f} m in 90 s: things standing near it may still be among them')
    extra = np.setdiff1d(near, copies)
    json.dump({'pid': pid, 'copies': copies.tolist(), 'extra': extra.tolist(), 'master': []}, open(STATE, 'w'))
    print(f'{len(near)} places stay with the player: {len(near) - len(extra)} known copies and {len(extra)} others. '
          f'Now stand still and run: noclip.py master')


def state():
    if not os.path.exists(STATE):
        sys.exit('nothing found yet: run "noclip.py find" while the player moves')
    s = json.load(open(STATE))
    h, pid = open_game()
    if pid != s['pid']:
        sys.exit('the game was restarted since: find again')
    return s, h


def beep(*tones):
    try:
        import winsound
        for hz in tones:
            winsound.Beep(hz, 250)
    except Exception:
        pass


def wait_still(h, copies, seconds=40):
    """Waits until the player has not moved for a third of a second."""
    until = time.time() + seconds
    while time.time() < until:
        a = centre(h, copies)
        time.sleep(0.3)
        if np.linalg.norm(centre(h, copies) - a) < 0.02:
            return True
    return False


def nudge(h, places, copies, d, seconds=0.25):
    """Shifts the position at `places` by the vector d for a moment. True if the game's own copies of the
    position went with it: then the game reads its position from some of them."""
    d = np.array(d, dtype=np.float64)
    wait_still(h, copies)
    v = values(h, places).astype(np.float64)
    ok = np.isfinite(v).all(axis=1)
    rows = list(zip(places[ok].tolist(), (v[ok] + d).tolist()))
    c0 = centre(h, copies)
    began, most = time.time(), 0.0
    while time.time() - began < seconds:
        for a, target in rows:
            write_floats(h, a, target)
        if time.time() - began > seconds / 2:
            most = max(most, float(np.dot(centre(h, copies) - c0, d) / np.dot(d, d)))
    for a, back in zip(places[ok].tolist(), v[ok].tolist()):                # put them back
        write_floats(h, a, back)
    time.sleep(0.5)
    return most > 0.5


def master(d=(0.6, 0.0, 0.0)):
    s, h = state()
    known = np.array(s['copies'], dtype=np.uint64)
    copies = known[::max(1, len(known) // 200)]
    places = np.array(s['extra'], dtype=np.uint64)
    print(f'{len(places)} new places to try, shifted by {list(d)} m for a moment')
    if not nudge(h, places, copies, d):
        places = np.union1d(places, known)
        print(f'  not among them alone; trying all {len(places)} places together')
        if not nudge(h, places, copies, d):
            sys.exit('shifting all of them did not move the player: the position the game reads is not among them')
    while len(places) > 4:
        half = len(places) // 2
        a, b = places[:half], places[half:]
        if nudge(h, a, copies, d):
            places = a
        elif nudge(h, b, copies, d):
            places = b
        else:
            print(f'  neither half of {len(places)} moves it alone: it takes several of them together')
            break
        print(f'  down to {len(places)} places')
        s['master'] = places.tolist()
        json.dump(s, open(STATE, 'w'))
    s['master'] = places.tolist()
    json.dump(s, open(STATE, 'w'))
    print(f'the player moves through {len(places)} places:', [hex(a) for a in places.tolist()[:8]])
    print('position:', np.round(centre(h, copies), 2).tolist())


def put(h, s, delta, seconds=0.4):
    """Shifts every place the player moves through by `delta` (a vector, or a function of the seconds since
    the start), each from where it was, and holds it there for `seconds`."""
    places = np.array(s['master'], dtype=np.uint64)
    if not len(places):
        sys.exit('run "noclip.py master" first (standing still)')
    v = values(h, places).astype(np.float64)
    ok = np.isfinite(v).all(axis=1)
    rows = list(zip(places[ok].tolist(), v[ok].tolist()))
    began = time.time()
    while (t := time.time() - began) < seconds:
        d = delta(t) if callable(delta) else delta
        for a, b in rows:
            write_floats(h, a, [b[0] + d[0], b[1] + d[1], b[2] + d[2]])
        time.sleep(0.002)


def main():
    a = sys.argv[1:]
    if not a:
        sys.exit(__doc__)
    if a[0] == 'find':
        return find(int(a[1]) if len(a) > 1 else None)
    if a[0] == 'auto':
        beep(1200)                      # one high beep: move
        find(None)
        beep(500, 500)                  # two low beeps: stand still
        time.sleep(5)
        master()
        return beep(1200, 1500, 1800)   # three rising beeps: done
    if a[0] == 'near':
        st, h = state()
        return followers(h, st['pid'], np.array(st['copies'], dtype=np.uint64))
    if a[0] == 'master':
        return master([float(x) for x in a[1:4]] if len(a) > 3 else (0.6, 0.0, 0.0))
    h, pid = open_game()
    c = chain(h)
    p = world_of(h, c['owner'])
    if a[0] == 'where':
        return report(h, c, None)
    hold = float(a[a.index('--hold') + 1]) if '--hold' in a else 0.0
    if a[0] == 'gas':
        # gas VALUE MAXSECONDS: hold the right trigger through the stick table until the car has a physics body
        # ([owner+0x20]) and has moved 3 m, or MAXSECONDS; then release. Wakes a parked car's physics.
        import camloop
        t = camloop.find(h, pid)
        if not t:
            sys.exit('gas: no verified replay table')
        loop = camloop.Loop(h, c, t, active=False)
        p0, began = world_of(h, c['owner']), time.time()
        body = 0
        while time.time() - began < float(a[2]):
            loop.write_field(-12, float(a[1]), before=0.0, after=0.6)
            body = pointer(h, c['owner'] - 0x80 + 0x20)
            moved = float(np.linalg.norm(world_of(h, c['owner']) - p0))
            if LO <= body < HI and moved > 3:
                break
            time.sleep(0.2)
        loop.write_field(-12, 0.0, before=3.0, after=3.0)
        loop.stop()
        print(f'gas: {time.time() - began:.1f} s, moved {float(np.linalg.norm(world_of(h, c["owner"]) - p0)):.1f} m, '
              f'body {body:#x} ({"awake" if LO <= body < HI else "none"})')
        return
    if a[0] == 'camera':
        # camera test RX SECONDS: push the right stick by RX for SECONDS through the replay table; prints the view
        #   bearing before/after, the turn rate, and saves the sign to camera-sign.txt.
        # camera hold HEADING SECONDS: run the loop to bring the view to that heading (degrees, 0 = +x) and keep it.
        import camloop
        t = camloop.find(h, pid)
        if not t:
            sys.exit('camera loop: OFF (no verified replay table)')
        loop = camloop.Loop(h, c, t)
        if a[1] == 'test':
            rx, secs = float(a[2]), float(a[3])
            b0 = loop.bearing()
            began = time.time()
            while time.time() - began < secs:
                loop.write(rx)
                time.sleep(0.1)
            loop.write(0.0)
            time.sleep(1.0)
            b1 = loop.bearing()
            d = ((b1 - b0 + 180) % 360) - 180
            print(f'view bearing {b0:.1f} -> {b1:.1f} deg: {d:+.1f} in {secs:.1f} s at rx {rx:+.2f} ({d / secs:+.1f} deg/s)')
            if abs(d) > 2 and abs(rx) <= 0.6:          # (at rx 1.0 the view turns past 180 deg in 2 s: the sign wraps)
                sign = 1.0 if (d < 0) == (rx > 0) else -1.0
                open(os.path.join(HERE, 'camera-sign.txt'), 'w').write(f'{sign:+.0f} {abs(d / secs / rx):.1f} deg/s per unit rx\n')
                print(f'saved: sign {sign:+.0f} (positive rx turns the view {"clockwise" if sign > 0 else "anticlockwise"})')
        else:
            want, secs = float(a[2]), float(a[3])
            began = time.time()
            while time.time() - began < secs:
                r = loop.step(want)
                if r:
                    print(f'{time.time() - began:5.1f} s  bearing {loop.bearing():7.1f}  error {r[0]:+6.1f}  rx {r[1]:+.2f}', flush=True)
                time.sleep(0.02)
            loop.stop()
        return
    if a[0] == 'turn':                                   # turn DEGREES [--hold S]: face that heading (0 = +x, 90 = +y)
        target, began = p, time.time()
        while True:
            place(h, c, target, float(a[1]))
            if time.time() - began >= hold:
                break
            time.sleep(0.005)
    elif a[0] in ('goto', 'move'):
        target = np.array([float(x) for x in a[1:4]]) + (p if a[0] == 'move' else 0)
        began = time.time()
        while True:
            place(h, c, target)
            if time.time() - began >= hold:
                break
            time.sleep(0.005)
    elif a[0] == 'fly':
        d, secs = np.array([float(x) for x in a[1:4]]), float(a[4])
        target = p + d
        glide(h, c, [(0.0, p), (secs, target), (secs + hold, target)])
    elif a[0] == 'path':
        pts = [[float(v) for v in line.split()[:4]] for line in open(a[1]) if line.strip() and not line.lstrip().startswith('#')]
        target = np.array(pts[-1][1:])
        global ROUTE_PARTS
        ROUTE_PARTS = read_parts(a[1])
        if glide(h, c, [(t, np.array([x, y, z])) for t, x, y, z in pts]):
            return                      # on foot: glide printed its own RESULT (the character falls once the writes stop)
    else:
        sys.exit(__doc__)
    report(h, c, target)


IMG_PLAYER = 0x7efe9b8       # in the title's image: pointer to the entity the player controls (the car, when in one)
IMG_CHILD = 0x7efe9b0        # in the title's image: pointer to an entity attached to it; its position follows by itself
CAMERA = 0xd00227d80         # the camera's world position: never written by this tool
CELL = 32.0                  # positions are kept as x,y,z inside a 32 m cell, with the cell's two numbers as int16 in w


def image_base(h):
    psapi = ctypes.WinDLL('psapi')
    psapi.EnumProcessModulesEx.argtypes = [wt.HANDLE, ctypes.c_void_p, wt.DWORD, ctypes.POINTER(wt.DWORD), wt.DWORD]
    psapi.GetModuleBaseNameW.argtypes = [wt.HANDLE, ctypes.c_void_p, ctypes.c_wchar_p, wt.DWORD]
    mods, need = (ctypes.c_void_p * 4096)(), wt.DWORD(0)
    if not psapi.EnumProcessModulesEx(h, mods, ctypes.sizeof(mods), ctypes.byref(need), 3):
        sys.exit('cannot list the game\'s modules')
    name = ctypes.create_unicode_buffer(260)
    for m in mods[:need.value // 8]:
        if psapi.GetModuleBaseNameW(h, m, name, 260) and name.value.lower().startswith(('darner-image',)):
            return m
    sys.exit('the title\'s image is not loaded')


def pointer(h, addr):
    buf = np.empty(8, dtype=np.uint8)
    return int(buf.view(np.uint64)[0]) if read(h, addr, buf, 8) else 0


def chain(h):
    """The three places that hold the position of what the player controls, found from the image's global."""
    base = image_base(h)
    entity = pointer(h, base + IMG_PLAYER)
    ped = pointer(h, base + IMG_CHILD)
    if not LO <= entity < HI:                       # on foot: the player's own entity and its owner, nothing else
        owner = pointer(h, ped + 0x38) if LO <= ped < HI else 0
        if not (LO <= owner < HI and pointer(h, owner + 0x48) == ped):
            sys.exit(f'the player\'s entity was not found the known way (entity {ped:#x}, owner {owner:#x}): is the player in the world?')
        return {'what': 'the player on foot', 'owner': owner + 0x80, 'entity': ped + 0x70, 'node': 0, 'child': 0}
    owner = pointer(h, entity + 0x38)
    node = pointer(h, owner + 0x38) if LO <= owner < HI else 0
    if not (LO <= node < HI and pointer(h, owner + 0x48) == entity and pointer(h, node + 0x80) == owner):
        sys.exit(f'the player\'s vehicle was not found the known way (entity {entity:#x}, owner {owner:#x}, node {node:#x})')
    # The driver: its row stops following the car during glides, and the game then spawns traffic and parked cars
    # around that stale place (seen: 3 vehicles downtown; 139 within 20 s after writing the driver's rows too).
    pown = pointer(h, ped + 0x38) if LO <= ped < HI else 0
    drv = [ped + 0x70, pown + 0x80] if LO <= pown < HI and pointer(h, pown + 0x48) == ped else []
    # [entity+0x28]: an object with the car's transform (rotation +0x40.., position +0x70, cell form), the previous
    # transform (+0x80..+0xb0) and two zero rows at +0xc0/+0xd0 while gliding (velocity? tried with --vel).
    tr = pointer(h, entity + 0x28)
    return {'what': 'the vehicle the player is in', 'owner': owner + 0x80, 'entity': entity + 0x70, 'node': node + 0x70,
            'child': ped + 0x70 if LO <= ped < HI else 0, 'driver': drv, 'xform': tr if LO <= tr < HI else 0}


def world_of(h, addr):
    """World x, y, z of a position row kept inside a cell."""
    buf = np.empty(16, dtype=np.uint8)
    if not read(h, addr, buf, 16):
        return np.full(3, np.nan)
    f, w = buf.view(np.float32), buf.view(np.int16)
    return np.array([f[0] + w[6] * CELL, f[1] + w[7] * CELL, f[2]], dtype=np.float64)


def rotation(heading):
    """The 0x30 bytes before a vehicle position row: right, forward, up (each x,y,z,0); heading in degrees, 0 = +x.
    Seen 2026-11-30 in all three places (entity+0x40, owner+0x50, node+0x40): forward (cos, sin), right (sin, -cos)."""
    a = np.radians(heading)
    s, co = float(np.sin(a)), float(np.cos(a))
    return np.array([s, -co, 0, 0, co, s, 0, 0, 0, 0, 1, 0], dtype=np.float32).tobytes()


def place(h, c, target, heading=None, vel=None):
    """Puts what the player controls at a world position: the three places, one after the other at once.
    With a heading (degrees, 0 = +x, 90 = +y), in a car also writes the car's rotation (level, yawed) there.
    In a car whose physics is awake (a body at [owner+0x20], seen on every moving traffic car and on none standing),
    also writes the body: rotation +0x90..+0xb0, position +0xc0 (cell form), velocity `vel` at +0xd0 (and its copies
    +0x150, +0x170), angular velocity 0 at +0xe0 (+0x160, +0x180)."""
    if heading is not None and c['node']:
        rot = rotation(heading)
        for k in ('owner', 'entity', 'node'):
            k32.WriteProcessMemory(h, ctypes.c_void_p(c[k] - 0x30), rot, len(rot), None)
    if c['node']:
        body = pointer(h, c['owner'] - 0x80 + 0x20)
        if LO <= body < HI:
            x, y, z = (float(v) for v in target)
            cx, cy = round(x / CELL), round(y / CELL)
            row = np.array([x - cx * CELL, y - cy * CELL, z], dtype=np.float32).tobytes() + np.array([cx, cy], dtype=np.int16).tobytes()
            writes = [(0xc0, row)]
            if heading is not None:
                writes.append((0x90, rotation(heading)))
            if vel is not None:
                v = np.array([vel[0], vel[1], vel[2], 0], dtype=np.float32).tobytes()
                writes += [(0xd0, v), (0x150, v), (0x170, v), (0xe0, bytes(16)), (0x160, bytes(16)), (0x180, bytes(16))]
            for off, data in writes:
                k32.WriteProcessMemory(h, ctypes.c_void_p(body + off), data, len(data), None)
    x, y, z = (float(v) for v in target)
    if not (abs(x) < 20000 and abs(y) < 20000 and -200 < z < 3000):
        sys.exit(f'refused: {target} is not a place in the world')
    def rows(x, y, z):
        cx, cy = round(x / CELL), round(y / CELL)
        cell = np.array([cx, cy], dtype=np.int16).tobytes()
        return np.array([x - cx * CELL, y - cy * CELL, z], dtype=np.float32).tobytes() + cell, np.array([x, y, z], dtype=np.float32).tobytes() + cell
    inside, plain = rows(x, y, z)
    todo = [(c['owner'], inside), (c['entity'], inside), (c['node'], plain)] + [(a, inside) for a in c.get('driver', [])]
    # On foot, while the character is "awake" (moving, falling), a physics body owns the position and the game
    # undoes writes to the two rows above: the body is at [owner+0x20], its position row at +0xc0 (the body's
    # centre: the row at +0x140 is its offset from the character's position), its velocity at +0xd0.
    body = pointer(h, c['owner'] - 0x80 + 0x20) if not c['node'] else 0
    if LO <= body < HI:
        off = values(h, np.array([body + 0x140], dtype=np.uint64))[0].astype(np.float64)
        if np.isfinite(off).all() and np.abs(off).max() < 3 and np.linalg.norm(world_of(h, body + 0xc0) - off - world_of(h, c['owner'])) < 5:
            v = np.zeros(3) if vel is None else np.asarray(vel, dtype=np.float64)
            vb = np.array([v[0], v[1], v[2], 0], dtype=np.float32).tobytes()
            # every copy (moving cars keep velocity at +0xd0/+0x150/+0x170, angular at +0xe0/+0x160/+0x180): a solver that
            # restores from a copy we leave stale would undo the move (night tests wrote +0xc0 and +0xd0 only: glides stalled)
            todo += [(body + 0xc0, rows(x + off[0], y + off[1], z + off[2])[0]), (body + 0xd0, vb), (body + 0x150, vb),
                     (body + 0x170, vb), (body + 0xe0, bytes(16)), (body + 0x160, bytes(16)), (body + 0x180, bytes(16))]
    if PIN_SINK is not None:                      # -Remote: collected for the layer's pin table instead (noclip glide)
        PIN_SINK.extend((addr, row) for addr, row in todo if addr)
        return
    for addr, row in todo:
        if addr:
            k32.WriteProcessMemory(h, ctypes.c_void_p(addr), row, len(row), None)


def headings(points, start=None):
    """Heading (degrees) of each segment: its direction of travel on the ground; segments that do not move along
    the ground (holds, lifts) or jump (over 150 m/s) keep the heading of the next moving segment (the first ones)
    or of the previous one."""
    out = []
    for (t0, p0), (t1, p1) in zip(points, points[1:]):
        d = np.asarray(p1[:2], float) - np.asarray(p0[:2], float)
        fast = t1 - t0 > 0 and np.linalg.norm(d) / (t1 - t0) > 150
        out.append(None if np.linalg.norm(d) < 0.5 or fast or t1 <= t0 else float(np.degrees(np.arctan2(d[1], d[0]))))
    nxt = next((v for v in out if v is not None), start)
    for i, v in enumerate(out):
        if v is None:
            out[i] = nxt
        else:
            nxt = v
    return out


PIN_SINK = None      # -Remote: place() collects its position rows here for the pin table instead of writing them
VEL_ROW = int(sys.argv[sys.argv.index('--vel') + 1], 16) if '--vel' in sys.argv else None   # test: --vel c0
ROUTE_PARTS = []     # "# part: NAME FROM TO" lines of the path file (seconds into the route): tag segment 1, 2, ... in file order


def read_parts(path):
    """The "# part: NAME FROM TO" lines of a path file (same syntax as bench.ps1 Read-PathFile), as (name, from, to)."""
    import re
    out = []
    for line in open(path):
        m = re.match(r'^\s*#\s*part:\s*(\S+)\s+([\d.]+)\s+([\d.]+)', line)
        if m:
            out.append((m.group(1), float(m.group(2)), float(m.group(3))))
    return out


def segment_at(parts, t):
    """Tag segment at route time t: 1, 2, ... for the first part (file order) with FROM <= t < TO; 0 outside every part."""
    for k, (_, a, b) in enumerate(parts, 1):
        if a <= t < b:
            return k
    return 0


def glide(h, c, points, turn=True, turn_seconds=1.0):
    """Moves along (seconds, position) points in straight lines, writing about 200 times a second, or once
    every S seconds with "--every S" (steps: on foot the game undoes most of a continuous stream of writes).
    In a car (and unless --no-turn) the car is also turned to face its direction of travel, turning over
    `turn_seconds` at the start of each segment from the previous segment's heading."""
    every = float(sys.argv[sys.argv.index('--every') + 1]) if '--every' in sys.argv else 0.005
    # ON FOOT (2026-11-30 19:5x, foot.py): the character is flown in its physics body's "in the air" mode: each tick
    # foot.hover writes the P/O rows, the body's position copies (+0xc0, +0x210, +0x250) and its velocity (+0xd0,
    # +0x150, +0x170; vz + 0.5). The game keeps that mode only while nothing is within about 14-15 m below the
    # character (measured: lost at 14.5 m over the street, kept at 25 m over open street, 35 m over S1 at 10 and
    # 40 m/s); below that it snaps the character to the ground and it falls (hurt, killed). So every point of the
    # path is raised by --foot-up M (default 30 m; the city route's z are car heights, street + 3.5).
    foot_mode = not c['node']
    if foot_mode:
        import foot as ft
        up = float(sys.argv[sys.argv.index('--foot-up') + 1]) if '--foot-up' in sys.argv else 30.0
        points = [(t, np.asarray(p, dtype=np.float64) + np.array([0.0, 0.0, up])) for t, p in points]
        fP, fO = c['entity'] - 0x70, c['owner'] - 0x80
        fstats = []
        pins = ft.Pins()
        print(f'on foot: path raised {up:.0f} m, body-mode flight (foot.hover); layer pins {"ON" if pins.r else "off"}', flush=True)
        # gentle start: go to the first point (high) and hold it until the body exists and has been there 2 s (max 30 s)
        p_first, since_body, t_hold = points[0][1], None, time.time()
        while time.time() - t_hold < 30:
            B, pre = ft.hover_pinned(h, fP, fO, p_first, np.zeros(3), 0.5, pins)
            since_body = (since_body or time.time()) if B else None
            if since_body and time.time() - since_body >= 2.0:
                break
            time.sleep(every)
        print(f'on foot: body held {0 if since_body is None else time.time() - since_body:.1f} s at the first point after {time.time() - t_hold:.1f} s', flush=True)
    hd = headings(points) if turn and (c['node'] or foot_mode) and '--no-turn' not in sys.argv else [None] * (len(points) - 1)
    loop = None
    if c['node'] or foot_mode:
        import camloop
        t = camloop.find(h, game_pid())
        if t:
            active = '--no-camera' not in sys.argv
            loop = camloop.Loop(h, c, t, active)
            print(f'camera loop: {"ON" if active else "LOG ONLY (the game steers its own camera)"} (replay table at '
                  f'{t["rx"]:#x}, sign {loop.SIGN:+.0f}; log {loop.log.name})', flush=True)
        else:
            print('camera loop: OFF (no verified replay table: start the game with start-game-car.ps1 without -NoLoop)', flush=True)
    # -Remote (start-game-car.ps1 -Remote <name>): the layer's remote block for the camera's stick, the frame clock and
    # the position pins (car only); outside writes stay as the fallback when a pin is refused or fails
    import rclient
    R = rclient.get(game_pid()) if c['node'] and not foot_mode else None
    pins_ok = R is not None and '--no-pins' not in sys.argv
    pins_checked = False
    if R:
        if loop:
            loop.remote = R
        print(f'remote block: ON (frames {R.frames()}, polls {R.polls()}; position pins {"ON" if pins_ok else "off"})', flush=True)
    # Position tags for the layer's per-frame record (DARNER_BENCH_CSV, block version 3): written once per pass below
    # through the same ready block the pins use (on foot: foot.Pins' client; in a car: R).
    tagger = pins.r if foot_mode else R
    if tagger is not None and not hasattr(tagger, 'tags'):
        print('tags: off (the remote client has no tags method)', flush=True)
        tagger = None
    seats = ped_pool(h, c) if c['node'] else None
    passenger, next_seat, gunman, kill_until, gone_since, gone = None, 0.0, 0, 0.0, None, None
    kill = '--kill' in sys.argv       # off by default: moving him out of the car killed the player (2026-11-30 17:46)
    began = time.time()
    print(f'PATH START {began:.3f}', flush=True)
    prev = hd[0]
    for i, ((t0, p0), (t1, p1)) in enumerate(zip(points, points[1:])):
        a1 = hd[i]
        a0 = prev if prev is not None else a1
        while (t := time.time() - began) < t1:
            heading = None
            if a1 is not None:
                k = min(1.0, max(0.0, (t - t0) / turn_seconds))
                heading = a0 + (((a1 - a0 + 180) % 360) - 180) * k
            vel = (p1 - p0) / (t1 - t0) if t1 > t0 and np.linalg.norm(p1 - p0) / (t1 - t0) < 150 else np.zeros(3)
            tgt = p0 + (p1 - p0) * (min(1.0, max(0.0, (t - t0) / (t1 - t0))) if t1 > t0 else 1.0)
            if foot_mode:
                B, pre = ft.hover_pinned(h, fP, fO, tgt, vel, 0.5 if abs(vel[2]) < 0.1 else 0.0, pins)   # r6: no +0.5 bias on climbs/descents (r5 jitter +-0.5 m in the final climb)
                lastz = getattr(glide, '_lastz', tgt[2]); glide._lastz = tgt[2]     # what the game moved = pre - the z WE wrote last
                fstats.append((t, pre - lastz, 1.0 if B else 0.0, ft.f32(h, CAMERA + 8)[0] - tgt[2]))
            elif pins_ok:
                global PIN_SINK
                PIN_SINK = []
                place(h, c, tgt, heading, vel)             # rotation rows still written outside; the position rows go to pins
                rows_now, PIN_SINK = PIN_SINK, None
                with R.pins() as pb:
                    for k, (a, row) in enumerate(rows_now[:64]):
                        pb.set(k, a, row)
                if not pins_checked and R.wait_frame(2, timeout=1.0):
                    pins_checked = True
                    st = [R.pin_status(k)[0] for k in range(len(rows_now))]
                    if any(s in (2, 3) for s in st):
                        pins_ok = False
                        R.clear_pins()
                        print(f'remote block: pins refused/failed (status {st}): outside writes from {t:.1f} s', flush=True)
                    else:
                        print(f'remote block: {len(rows_now)} position pins applied (status {st})', flush=True)
            else:
                place(h, c, tgt, heading, vel)
            if tagger is not None:
                try:
                    spd = float(np.linalg.norm(vel))
                    hdg = 0.0 if spd < 0.05 else float(heading if heading is not None else (a1 if a1 is not None else 0.0))
                    tagger.tags(segment_at(ROUTE_PARTS, t), float(tgt[0]), float(tgt[1]), float(tgt[2]), hdg, spd, float(tgt[2]))
                except Exception as e:
                    print(f'tags: off ({e})', flush=True)
                    tagger = None
            if seats and t > next_seat:
                next_seat = t + (0.2 if kill_until > t else 1.0)
                other = second_person(h, seats)
                if other and passenger is None:
                    passenger, gunman = t, other
                    print(f'PASSENGER at {t:.1f} s (ped {other:#x} in the player\'s vehicle)', flush=True)
                    if kill:
                        # (his health field is not known yet: the best-effort attempt is moving him 2 km away for 2 s)
                        kill_until = t + 2.0
                        print(f'PASSENGER: moving him away (his rows 2 km east, for 2 s) at {t:.1f} s', flush=True)
                        subprocess.Popen(['powershell', '-NoProfile', '-ExecutionPolicy', 'Bypass', '-Command',
                                          f"Start-Sleep 5; & '{HERE}\\shot.ps1' -Out '{HERE}\\passenger-{int(began)}-{int(t)}s.png' -Width 640"])
                if passenger is not None and gone is None:
                    if other is None:
                        gone_since = gone_since if gone_since is not None else t
                        if t - gone_since >= 3:
                            gone = t
                            print(f'PASSENGER GONE after {gone_since - passenger:.1f} s', flush=True)
                    else:
                        gone_since = None
            if kill_until > t and gunman:
                gp = world_of(h, c['owner']) + np.array([2000.0, 0.0, 0.0])
                go = pointer(h, gunman + 0x38)
                cx, cy = round(gp[0] / CELL), round(gp[1] / CELL)
                row = np.array([gp[0] - cx * CELL, gp[1] - cy * CELL, gp[2]], dtype=np.float32).tobytes() + np.array([cx, cy], dtype=np.int16).tobytes()
                for addr in (gunman + 0x70, go + 0x80 if LO <= go < HI else 0):
                    if addr:
                        k32.WriteProcessMemory(h, ctypes.c_void_p(addr), row, 16, None)
            if loop:
                r = loop.step(a1 if a1 is not None else heading)
                if r and '--camlog' in sys.argv:
                    print(f'cam {t:6.1f} s  error {r[0]:+6.1f}  rx {r[1]:+.2f}', flush=True)
            if VEL_ROW is not None and c.get('xform') and t1 > t0:
                v = vel.astype(np.float32).tobytes() + bytes(4)
                k32.WriteProcessMemory(h, ctypes.c_void_p(c['xform'] + VEL_ROW), v, 16, None)
            if pins_ok:
                R.wait_frame(1, timeout=0.2)                # once per presented frame (the pins are applied at Present)
            else:
                time.sleep(every)
        prev = a1 if a1 is not None else prev
    if foot_mode:
        # hold the last point 7 s (the read-back), then the statistics; the writes stop afterwards and the character falls
        end, began2 = points[-1][1], time.time()
        hold = []
        while time.time() - began2 < 7.0:
            B, pre = ft.hover_pinned(h, fP, fO, end, np.zeros(3), 0.5, pins)
            hold.append((pre - end[2], 1.0 if B else 0.0))
            if loop:
                loop.step(prev)
            time.sleep(every)
        if loop:
            loop.stop()
        a = np.array(fstats)
        t_eng = 0.0                                                   # the gentle start: scored from PATH START
        # The clean check counts from 5 s after PATH START: the first 5 s are the route's own hold at the first point, a
        # warm-up before the first scored part, and the game sometimes takes the body away once just after arriving.
        w = a[a[:, 0] >= 5.0] if (a[:, 0] >= 5.0).any() else a
        hz = np.array(hold)
        cam = w[:, 3]
        import os as _os
        _os.makedirs(_os.path.join(HERE, 'drives'), exist_ok=True)
        np.savetxt(_os.path.join(HERE, 'drives', time.strftime('foot-%Y%m%d-%H%M%S.csv')), a, delimiter=',', fmt='%.4f',
                   header='t,game_moved_z_before_write,body,camera_z_minus_target', comments='')
        print(f'FOOT: {len(a)} writes ({len(a) / max(1e-6, a[-1, 0]):.0f}/s); body present {100 * w[:, 2].mean():.1f}% of writes from 5 s after PATH START; '
              f'height the game moved between writes: median {100 * np.median(np.abs(w[:, 1])):.1f} cm, 95th pct {100 * np.percentile(np.abs(w[:, 1]), 95):.1f} cm, '
              f'max {100 * np.abs(w[:, 1]).max():.0f} cm; camera z - target z: median {100 * np.median(cam):.0f} cm, '
              f'5-95 pct {100 * np.percentile(cam, 5):.0f}..{100 * np.percentile(cam, 95):.0f} cm (wobble {100 * (np.percentile(cam, 95) - np.percentile(cam, 5)):.0f} cm)', flush=True)
        lost = a[:, 2] < 0.5
        if lost.any():
            print(f'FOOT: body mode lost at {", ".join(f"{t:.1f}" for t in a[lost, 0][np.r_[True, np.diff(a[lost, 0]) > 1.0]][:10])} s (the clean check counts from 5.0 s)', flush=True)
        here = world_of(h, c['owner'])
        applied = pins.applied()
        pins.off()
        print(f'pins: {pins.updates} updates; status/applied per pin {applied}', flush=True)
        import subprocess as _sp
        pic = _os.path.join(HERE, time.strftime('foot-end-%Y%m%d-%H%M%S.png'))
        _sp.run(['powershell', '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', _os.path.join(HERE, 'shot.ps1'), '-Out', pic, '-Width', '640'], capture_output=True)
        hurt = None
        try:
            from PIL import Image
            img = Image.open(pic).convert('RGB')
            if img.width != 640:            # the layer's own pictures are full size; the bar's place below is for 640 wide
                img = img.resize((640, round(img.height * 640 / img.width)))
            im = np.asarray(img).astype(int)
            r = im[11, 19:80]
            part = (r[:, 0] > 85) & (r[:, 0] - r[:, 2] > -10)
            hurt = bool(part.sum() > 30 and (r.max(1) > 150).sum() / part.sum() < 0.99)   # the bar is hidden at full health
        except Exception as e:
            print('picture check failed:', e)
        maxmove = float(np.abs(w[:, 1]).max())
        print(f'clean check: body {100 * w[:, 2].mean():.1f}% from 5 s after PATH START (need 100); largest height the game moved {100 * maxmove:.0f} cm (need <= 50); '
              f'end {100 * np.linalg.norm(here - end):.0f} cm from the target (need <= 50); health bar shown/hurt: {hurt} ({_os.path.basename(pic)})', flush=True)
        # The picture test for the health bar reads a fixed strip of the screen and gives false alarms over light
        # buildings (two unhurt end pictures on 2026-11-30 20:37/20:41), so it is printed above but does not decide:
        # a character whose body was never lost and never slipped has not fallen, and falling is what hurts it.
        ok = w[:, 2].min() > 0.5 and maxmove <= 0.5 and np.linalg.norm(here - end) <= 0.5
        print(f'held the last point 7 s: body {100 * hz[:, 1].mean():.0f}%, the game moved it at most {100 * np.abs(hz[:, 0]).max():.1f} cm; '
              f'position {np.round(here, 2).tolist()} (target {np.round(end, 2).tolist()})')
        print('RESULT:', 'at the target and staying there' if ok else 'NOT held: body mode lost or the position moved (see FOOT lines)')
        return True
    if loop:
        loop.stop()
    if R is not None:
        R.clear_pins()
    place(h, c, points[-1][1], prev, np.zeros(3))
    if passenger is not None:
        print(f'PASSENGER: run not clean (a second person got into the car at {passenger:.1f} s' + (f', gone at {gone:.1f} s)' if gone else ', still there at the end)'), flush=True)
    elif seats is None and c['node']:
        print('note: the passenger check was off (the vehicle\'s seat slots were not found)', flush=True)


def seat_slots(h, c):
    """Where the player's vehicle keeps its occupants: the 8-byte slot in the vehicle entity (first 0x3000 bytes) that
    holds the player's ped; the seats are taken to be the slots around it. Returns (slots, player ped, ped vtable)."""
    e = c['entity'] - 0x70
    ped = pointer(h, image_base(h) + IMG_CHILD)
    buf = np.empty(0x3000, dtype=np.uint8)
    if not (LO <= ped < HI) or not read(h, e, buf, 0x3000):
        return None
    q = buf.view(np.uint64)
    hits = np.flatnonzero(q == np.uint64(ped))
    if not len(hits):
        return None
    slots = sorted({e + 8 * int(i) + 8 * k for i in hits for k in range(-4, 9)})
    return slots, ped, pointer(h, ped)


def ped_pool(h, c):
    """For the passenger check: the address range that holds the people objects (vtable img+0x62f7170, 0x100 apart)
    around the player's own, found by one scan. Returns (low, high, player ped, vtable, the car's row address)."""
    base = image_base(h)
    ped = pointer(h, base + IMG_CHILD)
    if not LO <= ped < HI:
        return None
    vt = pointer(h, ped)
    lo = hi = ped
    for rb, size in regions(h):
        if not rb <= ped < rb + size:
            continue
        a0, a1 = max(rb, ped - (4 << 20)), min(rb + size, ped + (4 << 20))
        buf = np.empty(a1 - a0, dtype=np.uint8)
        if read(h, a0, buf, a1 - a0):
            hits = np.flatnonzero(buf[: (a1 - a0) // 8 * 8].view(np.uint64) == np.uint64(vt))
            if len(hits):
                lo, hi = a0 + 8 * int(hits[0]), a0 + 8 * int(hits[-1])
                hi = min(a1 - 0x100, hi + 0x80000)       # room for people who appear later in the pool
    return [lo, hi, ped, vt, c['entity'], 0]


def second_person(h, seats):
    """A person object other than the player whose own position row is within 1.2 m of the car, seen twice in a row
    (the scripted gunman sat 0.3 m from the car's position; people on the street are 3 m or more away)."""
    lo, hi, ped, vt, car_row, _ = seats
    size = hi - lo + 0x100
    buf = np.empty(size, dtype=np.uint8)
    if not read(h, lo, buf, size):
        return None
    car = world_of(h, car_row)
    q = buf[: size // 8 * 8].view(np.uint64)
    found = None
    for i in np.flatnonzero(q == np.uint64(vt)):
        a = lo + 8 * int(i)
        o = 8 * int(i) + 0x70
        if a == ped or o + 16 > size:
            continue
        xyz = buf[o:o + 12].view(np.float32).astype(np.float64)
        cell = buf[o + 12:o + 16].view(np.int16)
        p = xyz + np.array([cell[0] * CELL, cell[1] * CELL, 0.0])
        if np.isfinite(p).all() and np.linalg.norm(p - car) < 1.2:
            found = a
            break
    seats[5] = seats[5] + 1 if found else 0
    return found if seats[5] >= 2 else None


def report(h, c, target):
    """What the game says after the writes stopped, read from places this tool does not write."""
    if target is None:
        print('moving', c['what'])
    for wait in ((0.0,) if target is None else (0.3, 3.0, 6.0)):
        time.sleep(wait if wait < 1 else wait - (0.3 if wait == 3.0 else 3.0))
        cam = values(h, np.array([CAMERA], dtype=np.uint64))[0].astype(np.float64)
        other = f' | driver (written too) {np.round(world_of(h, c["child"]), 2).tolist()}' if c['child'] else \
            f' | entity row {np.round(world_of(h, c["entity"]), 2).tolist()}'
        print(f'{"" if target is None else f"{wait:.1f} s after the last write: "}position {np.round(world_of(h, c["owner"]), 2).tolist()}'
              f'{other} | camera (not written) {np.round(cam, 2).tolist()}')
    if target is not None:
        off = float(np.linalg.norm(world_of(h, c['child']) - target)) if c['child'] else 0.0
        still = max(float(np.linalg.norm(world_of(h, c[k]) - target)) for k in ('owner', 'entity'))
        # The attached entity's row (the driver) can stop updating after a long glide (seen: frozen 836 m back
        # along a path, and still frozen while the car then glided 30 m with the camera following it, the
        # driver visible in the car): then the camera, also not written, is the witness.
        cam_off = float(np.linalg.norm(values(h, np.array([CAMERA], dtype=np.uint64))[0].astype(np.float64) - target))
        if off > 3 and cam_off < 20:
            print(f'note: the attached entity is {off:.0f} m away (its row stopped updating), the camera {cam_off:.1f} m')
            off = 0.0
        print('RESULT:', 'at the target and staying there' if still < 0.05 and not off > 3 else
              f'NOT at the target: the position is {still:.2f} m from it' + (f', the attached entity {off:.2f} m' if c['child'] else '')
              + ' (the game put it back, or moved it since)')


if __name__ == '__main__':
    main()
