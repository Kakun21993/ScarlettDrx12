# The fixed save

`bench-base\saves\` is the one save every benchmark run starts from, so everyone's numbers start from the same place.
It is the owner's own save, added by the owner's decision (2026-12-06, `docs/asset-policy.md`). The files are the
title's own save format and were not edited. The character loads seated at the beach bar (not in a vehicle), and the
UI setting "Bottom Right Prompts" is already Off.

Because it loads seated, `bench-base\seated` is there: with that file present `bench.ps1` adds the stand-up push at
46 s by itself (as `-Taps 1`). A save of your own that loads on foot goes in its own folder, without that file (see
below).

The title keeps its saves under the layer in `%LOCALAPPDATA%\darner\data\7952987A\saves` (`7952987A` is the title's
id; set `LiveSavesDir` in `kit-config.json` if yours differ).

You do not copy anything by hand. `tools\bench.ps1` does it:
1. it mirrors your own saves into `save-backups\before-bench\saves` (inside the kit; set by `SaveBackupDir`) and
   writes `save-backups\bench-in-progress.txt`;
2. it mirrors this fixed save over the live saves folder and starts the title;
3. at the end (also after a failure) it closes the title, mirrors your saves back and deletes the marker.

If a run was cut off (power, crash of the script), the marker stays. The next run then keeps your saves where they
are (it does not overwrite them) and puts them back at its end. Your saves are in
`save-backups\before-bench\saves` in the meantime.

## Your own save instead

Only when you need a different spot. Put it in a folder of its own, never over `bench-base` (updating the kit copy
would overwrite it):
`robocopy "%LOCALAPPDATA%\darner\data\7952987A\saves" C:\bench\darner-bench-kit\save\mine\saves /E`, then run
`bench.ps1 -Base mine`. If it loads with the character seated, add `-Taps 1`. Results from another save are not
comparable with `bench-base` results: say which save you used when you post them.
