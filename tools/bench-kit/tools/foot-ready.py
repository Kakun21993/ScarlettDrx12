"""foot-ready.py LAUNCH_UNIX: returns when the character (loaded seated) can be moved: the on-foot chain exists and its
row has left the seat (the replay's stand-up at 46 s), or 65 s after launch. Prints the time since launch."""
import sys, time
import numpy as np
import foot as f
import noclip as n
launch = float(sys.argv[1])
since = lambda: time.time() - launch
h, pid = n.open_game()
first = None
while since() < 120:
    try:
        b, P, O, B = f.objs(h)
    except SystemExit:
        P = O = 0
    if P and O and n.pointer(h, O + 0x48) == P:
        z = n.world_of(h, P + 0x70)
        if np.isfinite(z).all():
            if first is None:
                first = z
                print(f'{since():.1f} s: character at {np.round(z, 2).tolist()} (seated)', flush=True)
            elif np.linalg.norm(z - first) > 0.3 or since() > 65:
                print(f'FOOT READY {since():.1f} s: at {np.round(z, 2).tolist()}', flush=True)
                sys.exit(0)
    time.sleep(0.1)
print('FOOT NOT READY'); sys.exit(1)
