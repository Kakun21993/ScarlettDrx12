r"""route-go.py ROUTE SECONDS (2026-12-04): starts the in-game route of bench.ps1 -InGame and waits for it.

Darner (route.rs, in a build with --features bench-remote, started with DARNER_BENCH_ROUTE and DARNER_REMOTE) flies the
player along the route itself. This tool only writes route_go (0x604) in the remote block once and then reads
route_state (0x07C) from the block every 20 ms. It never opens the game's process: no ReadProcessMemory or
WriteProcessMemory, so nothing outside the game takes its address-space lock during the flight.

Prints the lines bench.ps1 reads: "PATH START <unix>" when the layer starts flying (route clock zero, within 20 ms),
a FOOT line with the body's share, and "RESULT: at the target and staying there" when the layer is done with the body
present in at least 95% of the checked steps."""
import mmap
import os
import struct
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
SIZE, MAGIC = 0x2000, 0x314D5256
OFF_MAGIC, OFF_VERSION, OFF_FRAMES = 0x000, 0x004, 0x010
OFF_ROUTE_STATE, OFF_ROUTE_GO = 0x07C, 0x604
NAMES = {0: 'idle', 1: 'holding the first point', 2: 'flying', 3: 'holding the last point', 4: 'done', 5: 'given up',
         6: 'no route file'}


def u32(m, off):
    return struct.unpack_from('<I', m, off)[0]


def main():
    route, seconds = sys.argv[1], float(sys.argv[2])
    name = open(os.path.join(HERE, 'remote-name.txt')).read().strip()
    m = mmap.mmap(-1, SIZE, tagname=name)
    t0 = time.time()
    while u32(m, OFF_MAGIC) != MAGIC:
        if time.time() - t0 > 30:
            print('RESULT: NOT started: no remote block (DARNER_REMOTE) from the game'); return 3
        time.sleep(0.1)
    if u32(m, OFF_VERSION) < 4:
        print(f'RESULT: NOT started: the remote block is version {u32(m, OFF_VERSION)}; the in-game route needs 4 '
              '(a darner.exe built from a tree with route.rs and --features bench-remote; main does not have route.rs yet)'); return 3
    go = (int(time.time()) & 0xFFFFFFFE) or 2
    if go == u32(m, OFF_ROUTE_GO):
        go += 2
    struct.pack_into('<I', m, OFF_ROUTE_GO, go)
    print(f'route: asked the layer to fly {os.path.basename(route)} ({seconds:.0f} s), route_go {go:#x}', flush=True)
    asked, last, started = time.time(), None, None
    limit = 30 + seconds + 7 + 30
    while time.time() - asked < limit:
        st = u32(m, OFF_ROUTE_STATE)
        phase, permille = st & 0xFF, st >> 8
        if phase != last:
            print(f'route: {NAMES.get(phase, phase)} at {time.time() - asked:.1f} s (frames {struct.unpack_from("<Q", m, OFF_FRAMES)[0]})', flush=True)
            last = phase
        if phase == 2 and started is None:
            started = time.time()
            print(f'PATH START {started:.3f}', flush=True)
        if phase in (4, 5, 6):
            break
        time.sleep(0.02)
    st = u32(m, OFF_ROUTE_STATE)
    phase, permille = st & 0xFF, st >> 8
    print(f'FOOT: in-game route ({NAMES.get(phase, phase)}); body present {permille / 10:.1f}% of the layer\'s steps from 5 s '
          f'after PATH START; no outside memory access', flush=True)
    if phase == 4 and permille >= 950:
        print('RESULT: at the target and staying there'); return 0
    print(f'RESULT: NOT held ({NAMES.get(phase, phase)}, body {permille / 10:.1f}%)'); return 4


if __name__ == '__main__':
    sys.exit(main())
