# Known stops, by address

When the game stops, `%LOCALAPPDATA%\Darner\data\<title id>\crashes.log` gets an
entry like this one:

```
Darner: unhandled exception 0x80000003 at darner-image-b99f876b74d4a77f.dll+0x2219650
```

The part after `+` is where in the game the stop happened. `b99f876b…` is the
game's Series 1.0.2.1 executable; the addresses below are for that build. Look
for yours here before opening an issue. If it is listed, add your logs to the
issue named there rather than opening a new one.

Each entry says what is known, and nothing more. "Cause not known" means just
that.

## `+0x2219650`: Series S with DLAA

- **What you see:** `0x80000003` during the boot screens, at every start since
  a settings change. The registers read `rdx = rdi = 0x882000` and
  `r8 = rsi = 0x10000`.
- **What it is:** the Series S game stops when its scene is DLAA's 1920x1080
  (CONSOLE: SERIES S with DLSS at DLAA, or SERIES S PICTURE: 1920X1080 (DLAA)).
- **What to do:** edit `%LOCALAPPDATA%\darner\darner-settings.txt`:
  - change `DARNER_MENU_S_RES=1080` to `720`. On Series S that line sets the
    DLSS mode, so changing `DARNER_MENU_DLSS` alone is not enough;
  - or change `DARNER_MENU_CONSOLE=series-s` to `series-x`. Series X runs DLAA;
  - or delete the file.
- **Fix:** #750. **Reports:** #707, #710, #969, #1130, #1152, #1210, #1228.

## `+0x2237178` or `+0x2237320`: the game's package mounts

- **What you see:** within a second of the start, at `System Init`, frame 0.
  `+0x2237178` is an `0x80000003`, and `+0x2237320` a read of address 0. Both
  sit under `+0x2236dae` in the stack. In #1102's log the game opens
  `appdata0.rpf` and no other archive.
- **What it is:** the game sets up its package mounts (`packroot:/`,
  `packcache:/config`) and one step failed. This comes from a static reading of
  the function in an upstream report. Upstream reproduced it by removing
  `appdata0.rpf` (an upstream report). In #1102, an `appdata0.rpf` of the right
  size but other contents stopped here, and a copy from another source got
  past it.
  At `+0x2237178`, the registers `rax = rbx = rcx = 0`, `rdx = 0x66` are the ones a missing
  `appdata0.rpf` gives.
- **What to do:**
  - Keep `game_scarlett_master.exe` in the folder that holds the package's
    archives. Darner maps the game's `G:` drive to the executable's folder. In
    #1255 the executables were at the root and the package one folder deeper,
    so the game's lookup of `G:\appdata0.rpf` missed.
  - Check the archives are there under their own names: a download's second
    copy is saved as `appdata0 (1).rpf`, which the game never opens (#1190).
  - Use the `appdata0.rpf` of the same package as the executable (#1102).
  - #1217 checks both before the start.
- **Reports:** #1102, #1190, #1255.

## `+0x1ce6e13`: the game's check of its data

- **What you see:** an `0x80000003` at `System Init`, frame 0, right after the
  first archives open, often right after `levels.rpf`.
- **What it is:** the game's own check of its data at start. In #474 five
  archives were cut short. In #1102 it came once a mismatched `appdata0.rpf` had
  been replaced, so other files did not match either.
- **What to do:** check the 12 archives beside the executable against the sizes
  listed in #474, and take them all from one complete copy of the package.
- **Reports:** #474, #602, #727, #1102.

## `+0x29defb1`: damaged game files of the right size

- **What you see:** an `0x80000003` one to four minutes into the start, while
  the loading screen is up. The stack is `+0x2225c03`, `+0x21b7851`,
  `+0x2afe5c3`.
- **What it is:** a lookup table of the game's own is left almost empty. In
  an upstream report, three files had the right sizes but zero-filled blocks,
  written by a download that was paused and resumed. One of them was
  `pack\story000_restofworld\story000_restofworld.rpf`, with its first 16 MiB
  zeroed. Replacing them ended the stop.
- **What to do:** check the files themselves, including the `pack` folder.
  Every `.rpf` should start with the bytes `9FPR`. #1217 checks that before the
  start. Blocks zeroed further into a file only show by comparing whole-file
  hashes with a copy known to be good.
- **Reports:** #1250.

## `+0x2215c35` or `+0x23cf683`: the game's hang watchdog

- **What you see:** a write to address 0 on a thread of the game's own (its
  thread starts at `+0x2215eca`). Before it, frames stop coming for 10 seconds or
  more: the picture freezes, and the sound may go on.
- **What it is:** the game crashes on purpose when its main loop's heartbeat
  has not changed for 30 one-second ticks (#1428 found the loop). It shows what
  stalled, not why.
- **What to do:** if it happens on the first start after a new `darner.exe`,
  the shaders are most likely being made again. Run F1, PRELOAD SHADERS (or
  `darner.exe play --preload`) once. The maintainer follows these stalls in
  #628, and #846 and #990 hold more of them. To see what the stall turns into,
  a diagnostics build can keep the game going through it:
  `--set DARNER_POKE=71b6340:1` sets the watchdog's quit flag (#1428).
- **Reports:** #628, #846, #990, #1031, #1100, #1180, #1221, #1419.

## `+0x3e42541`: after the title screen

- **What you see:** an `0x80000003` a few seconds after pressing A on the title
  screen. The stack has 21 frames, and some registers are the same on every PC:
  `rcx = 0x1f31873945e`, `rsi = 0xf98c39ca2f0cd62a`,
  `rdi = 0x29db39a8e9fc1f17`.
- **What it is:** a check of the game's own. A key the game looks up while
  loading is registered only from `data\ttdb\graphics\ttdb_graphics.ttpf`
  (34,411,776 bytes). A package whose `data\ttdb` holds only `ttdb_peds.ttpf`,
  `ttdb_props.ttpf` and `textures_loose.ttpf`, with no `graphics` folder, never
  opens it, and the game stops here (#421, #595, #1622). The port source's troubleshooting
  guide names the same file for the same registers. In #345, another player said
  a corrupted game file had caused the same stop for them, so a damaged copy of
  that file may do it too; that is not shown.
- **What to do:** the start checks for the file and stops with a message naming
  it when it is missing or of another size (`DARNER_SKIP_FILE_CHECK=1` turns
  the check off). Take `ttdb_graphics.ttpf` from a complete copy of the
  package, and check the other archives as above. If the file is there with its
  size and the stop still comes, add your logs to #421.
- **Reports:** #345, #421, #595, #1234, #1622.

## `+0x4dcbc9d`: about 15 seconds after the start, no audio output

- **What you see:** an `0x80000003` about 15 seconds after the start, around
  frame 82. The port source's guide gives the registers `rax = 0x17fb0`, `rbx = 0x50`,
  `rsi = r8 = 0x6c0`. This address is from the port source's guide for its build of the
  game; it has not been seen in a Darner report, and Darner's own address for
  it has not been looked up.
- **What it is:** the game could not set up the default playback device (it uses
  Windows' spatial audio, `ISpatialAudioClient`, on it) and went on with no
  output. In that mode its audio mix takes the audio stream's lock and returns
  without giving it back, so the audio thread waits forever, the effect command
  buffers the game fills every tick are never emptied, and the game breaks when
  one is full. Darner's #305 and #256 describe the same two causes: no playback
  device at all, and a device whose spatial audio stream cannot be made.
- **What to do:** Darner checks both before the game runs and says so at the
  start (`NO AUDIO OUTPUT: THE GAME FREEZES WHEN LOADING`). Turn on a playback
  device, even a virtual one, in Windows' sound settings. The port source's guide adds that
  on the one PC where it saw this, the default device had never had spatial
  sound set, and setting it once (Settings > System > Sound > your device >
  Spatial sound > Windows Sonic for Headphones, then back to Off if you like)
  made the setup succeed from then on. Which step failed there is not known.

## `+0x247af2d`: at the start, after a changed picture size (from the port source, not seen in Darner)

- **What you see:** an `0x80000003` at `System Init`, frame 0, at every start
  after the picture size was set to something other than the console preset's
  own output (3840x2160 for Series X, 1920x1080 for Series S), for example
  2560x1440 on Series X, or an ultrawide size. This is from the port source's guide; no
  Darner report has this address, and Darner patches the game itself for its
  1440p picture (`DARNER_NATIVE_SIZE`), so whether the same stop is reachable
  there has not been checked.
- **What it is:** in the port source's guide, the game's check of its pool of interface
  render targets fails when the output size is not the preset's.
- **What to do:** if you see this address after changing the picture size in F1,
  put the size back (the F1 menu's PICTURE SIZE / RESOLUTION at its first
  value, or delete `%LOCALAPPDATA%\darner\darner-settings.txt`), start once,
  and open an issue with both logs and the setting you changed.

## `+0x1dac734`: during Game Init

- **What you see:** an `0x80000003` on a thread at start, in `Game Init`, after
  the game's audio set-up. The stack is `+0x5b97b29`, `+0x63e78`, `+0x4eaa05a`,
  `+0x221c29c`, `+0x2215eca`. The registers read `rdx = 0x…00000001` and
  `r8 = r9 = 0xffffffff00000000`.
- **What it is:** a check of the game's own; the cause is not known. It has been
  seen on quite different PCs (AMD and Intel processors, 16 and 32 GB, Series X
  and Series S).
- **Reports:** #790, #1100.
