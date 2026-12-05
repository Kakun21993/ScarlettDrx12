# How to A/B a change

A way to say "this setting is faster (or slower) by N fps" that others can
repeat. One run says almost nothing: the same scene moves a fps or more from
one start to the next. This page uses only what Darner already logs and reads.

## Why A B B A

Runs drift. The card and CPU warm up and clock down, Windows does background
work, the shader and pipeline caches fill, and the game's own memory settles.
If you run A three times and then B three times, the drift lands on B. Run the
arms in the order **A B B A** (or A B B A A B B A for more runs): drift that is
steady over time then hits both arms alike and cancels in the means. With three
or more arms use **A B C C B A**, not A B C A B C, where A is always earlier
than C in every round.

## Before the first run

1. **Warm up first, and do not count it.** Start once with the exact settings
   you will test, reach the spot, and stay a few minutes so shaders are
   translated and pipelines built (the `WHAT LIMITS FPS (F2)` line tells you
   when shaders are still being made). Repeat after anything that changes
   shaders, the driver, or the build: the first run after one is a warm-up.
   Settings that change shaders (README: "makes the shaders build again") need
   their own warm-up for each arm.
2. **Same build, same save, same place.** Compare only runs of one
   `darner.exe`. Start each run from the same save, stand in the same place or
   walk the same route, and measure for a fixed time (3 to 5 minutes is
   enough; see "Standing still or moving" below). `DARNER_KEYS` with `DARNER_KEYS_FROM=world` presses keys at set
   seconds counted from the first world frame, so a route starts the same way
   whatever loading took. `DARNER_EXIT_AFTER_WORLD_S=<n>` ends the run `n`
   seconds after the world was first drawn, so every run has the same length.
3. **Change one thing.** Put the one setting in `darner-settings.txt`
   (or pass `--set DARNER_NAME=value`) for B, and leave everything else
   alone, including frame generation, the frame rate cap and the screen
   mode. Settings are read when the game starts, so **restart between arms**.
   Frame generation: leave it off for the test, or say it was on. The `N fps`
   line counts the frames the game renders, not the ones frame generation
   adds.
4. **A quiet PC.** No builds, downloads or other games, the same power plan,
   the same window state (in front, same size). Let the card cool for a minute
   between runs, and note the temperature if you can.

## What to read from the log

The play log is in `%LOCALAPPDATA%\darner\logs\` (or under `DARNER_HOME`).
Two lines matter:

- About every 5 s: `<N> fps, <M> ms/frame (...), <D> draws/frame, ...`. The
  `fps` value covers only the most recent counting interval of about 1 s, not
  the 5 s. Take the lines from your fixed window (for example the last 180 s of
  the run) and report their median and how many lines there were. For the
  average fps over the whole window, use the per-frame CSV below: 1000 times
  the number of complete frame intervals, divided by their total `frame_ms`.
- Every second: `frame times: <n> frames, median .. ms, p95 .., p99 .., longest ..`.
  The p99 is the "1 % low" of that second: `1000 / p99` is the 1 % low in fps.
  The average of these per-second p99s is not the whole-window p99 and is
  usually lower (in one reported 45 s run on another GPU: 56.7 ms against
  66.8 ms). Use the whole-window p99 from the CSV.

For the whole-window average fps and 1 % low, set `DARNER_BENCH_CSV=<new file>`:
one row per rendered frame (generated frames are not rows), and the file must
not exist yet. Take the 99th percentile of the individual `frame_ms` values
over your window; the 1 % low is `1000 / p99` (not the average of the slowest
1 %). Average fps is as above.
Before comparing two CSVs, check each is complete over the window: the writer
drops rows when it falls behind (`rows_lost`, a gap in `host_row`), and the
last quarter of a second may be missing when the title exits. Compare A and B
over the same interval, covered by both files: count only frame intervals with
both ends inside it, check `host_row` has no gap (a dropped row inside the
window) and that the last timestamp reaches the window's end (a cut-off tail
leaves `host_row` consecutive, so only the timestamp shows it). If a capture
ends early, say the comparison is incomplete or use the shorter window for
both runs.
The file has about 100 columns, documented at the top of
`crates/darner-gpu/src/bench.rs`. The few that matter here: `elapsed_ms`
(cut a window by it), `frame_ms`, `prep_ms` (the layer's preparing) against
the `card_*` columns such as `card_idle_ms` (the card's side), and for texture
lag `tex_due_layer_late` and `tex_oldest_due_frames`. The diagnostics build's
`scripts\bench.ps1` runs the game unattended and prints a table (average fps,
p99, 1 % low), plus pauses and hitches per minute; it needs that build.

Ignore a pair of runs whose `draws/frame` differ by more than about 10 %: the
scene was not the same, so the fps is not comparable.

## Standing still or moving

Standing at a fixed spot is the low-noise check for draw and CPU changes. It
hides texture-streaming lag, because nothing new is needed. For a texture or
memory change add a moving arm: record a walk once with
`DARNER_INPUT_RECORD=<file>` (it writes the pads' readings, so use a
controller) and replay it in every run with `DARNER_INPUT_REPLAY=<file>`, or
press keys with `DARNER_KEYS` and `DARNER_KEYS_FROM=world`. Expect more noise
than standing still, since traffic and crowds differ between runs: use more
runs, and look at the texture-late columns above as well as fps.

## How to compare

Use at least two runs per arm, in the order A B B A.

1. `A` = the mean of the A runs' average fps; `B` = the same for B. The 1 % low
   the same way.
2. **Noise floor** = the spread between runs of the same arm (the difference
   between the two A runs, and between the two B runs). Take the larger one.
3. If `|A - B|` is not clearly bigger than the noise floor, the result is **no
   change we could measure**. Do not call it a win or a loss. Say what the
   noise was, and that a smaller effect needs more runs or a longer window.
4. Look at the slope: if fps climbs or falls steadily through a run, it had
   not settled (still warming up, or throttling). Throw that run out and do it
   again; do not pick which runs count after you see the numbers. Decide the
   window and the number of runs before you start.

In a single run, `DARNER_HOT_AB=<file>` switches some settings while the game
runs: edit the file's `DARNER_NAME=value` lines, and the log gets
`hot-ab: segment N starts` and `hot-ab: segment N (...) frames .. median ..
ms p90 .. ms` lines per segment. Only settings that are read live follow it
(the check is in each setting's code, not the settings list), and settings that
change shaders or are read once at start do not. `DARNER_AB=<seconds>,<name>,..`
does the same on a timer in diagnostics builds. Use either only for a setting
you know follows it, and check the log that it did.

## What to put in an issue or pull request

- The build or commit, and whether it is release or diagnostics.
- GPU and driver version, CPU, RAM, Windows version, screen resolution, and
  whether the card is the one that shows the picture.
- The settings that differ between A and B (the exact lines), and the rest of
  `darner-settings.txt` if it is not empty.
- The place and route, the run length, how long the warm-up was, the order of
  the runs, and which window was counted.
- Whether the run was standing or moving, and if moving, the route.
- The four numbers: mean fps A, mean fps B, and the 1 % low for each, plus the
  spread inside each arm (the noise floor) and the number of runs.
- What you did not test. Do not state a speed-up that is inside the noise.

## Common traps

- Counting the first run after a build, a driver update or a shader-changing
  setting. It is a warm-up.
- Measuring while something else works: a build, a download, an update, a
  second program on the GPU, a game still loading.
- `DARNER_REMOTE` needs a build with the `bench-remote` cargo feature, which is
  not in releases. Compare fps only between builds made the same way.
- Different scenes: the character moved, or time of day, weather or crowds
  differ. Compare `draws/frame`.
- A different launch path. `darner.exe play` applies its own default settings
  (README, settings tables); a script or a plain `run` may start with different
  ones. Test the way users start the game and say which way you used.
- Changing two things at once, or leaving a setting from an earlier test in
  `darner-settings.txt`.
- Frame rate cap or frame generation changing between arms, so the fps limit
  is the cap and not the game.
- Looking at one run, one average, or the best of several. Report all runs.
- Reading a log line from the wrong time: the loading screens and menus run at
  other frame rates; count only the window in the world.
