"""rclient.py: the layer's remote block for the bench tools, or None. Used only when tools\remote-name.txt exists
(start-game-car.ps1 -Remote <name> writes it) and the block answers ready (magic and version, pid = the game's)."""
import os

HERE = os.path.dirname(os.path.abspath(__file__))


def get(pid=None):
    try:
        name = open(os.path.join(HERE, 'remote-name.txt')).read().strip()
    except OSError:
        return None
    if not name:
        return None
    try:
        import vremote
        r = vremote.Remote(name)
    except Exception:
        return None
    if not r.ready() or (pid and r.pid() != pid):
        return None
    return r
