# What was learned on the RX 7900 XTX (2026-11-23 to 2026-11-25)

One PC: i9-12900K (8 fast cores, 8 slow ones, 24 threads), 64 GB, Radeon RX 7900 XTX
24 GB, Windows 11, 1440p, Series X profile. Figures are of diagnostics builds with a
screenshot a second. Scenes are not the same from run to run, so read differences
under about 5 % as nothing. What a switch does is in the comment where it is read.

## Where a frame goes

Median of whole runs, same part of the prologue: 280 ms, then 124, 103, 75, now 46-65.
On the water (first boat mission) 46-53 ms.

The title needs 33 ms. Of a 55 ms frame on the water:

- **The thread that prepares submissions: 48 ms.** It is the wall. Steps of the lists
  18 (refreshes of host copies 10), steps done on the card 7, waiting for descriptor
  records 6, asking the write watch 5, copies in the card's memory 4, the title's bytes
  under shader writes 4.
- **The card: about 41 ms busy**, the next wall.
- **List calls: 36,000 a frame, 230 ms of work** spread over eight threads. In a street
  chase 67,000 calls and 430 ms.
- Descriptor records copied as plain bytes: 400,000 slots looked at, 40,000 mirrored a
  frame, most of them empty.
- Landing what shaders wrote: 16 MB a frame put as dwords, on a thread of its own.

## The one idea behind most of it

On the console the CPU and the graphics processor share memory. Here they do not, so
everything one writes and the other reads must be noticed and moved. Every large cost
is one of four: **noticing** writes of the title (write watch, guards), **noticing**
writes of shaders (hashes on the card, compares on the CPU), **moving** them, and
**waiting** until an order is safe. Gains came from making each of them narrower
(dwords, not pages), wider (threads, AVX2) or later (on the card, behind the frame),
in that order of size:

| What | Frame before | after |
|---|---|---|
| Descriptor records of draws' tables left to the draws | 280 ms | about 124 |
| Our hash passes over card copies, 64 threads a piece | card 79 ms | 66 |
| Preparing on a thread of its own, refreshes and records spread | 103 | 75 |
| List calls written down and translated by eight threads (`DARNER_THIN`) | 75 | 68 |
| Submissions joined, card steps, textures sent ahead | 68 | about 63 |
| Title bytes under shader writes compared with AVX2 on six threads | 14 ms of it | 4-7 |
| Stores into guarded memory looked at first, fewer guards reset | 69 ms of threads' time | about 6 |

(Each figure is from the run in which it was measured; they overlap and do not add up.)

## Faults found, and what they were

- **Boats sank, the sea plane went under.** The ocean's height and displacement maps are
  textures that compute passes write and the title's physics sample on the CPU. They were
  never brought back to title memory. Fixed by Geckomacabre's read-back as merged in
  fxceless/victory-fork f5c03f3b; on by default here (`DARNER_TEXTURE_BACK=0`: off).
  With it the boat stays up through a whole run; without it sank in every one.
- **A device loss about every 16 minutes**: a page fault inside a texture made in the same
  tenth of a second. A slot showed it before its upload had run.
  `DARNER_SHOW_AFTER=1`; none in the sessions since (likely fixed, not proven).
- **A rare lost write** (6 of 200 runs of a stress test): a view was mapped between our
  look at its guards and our lock, and views were opened one after another. None in 603
  runs after.
- **Blocky patches**: indirect dispatches cut at 65,535 groups.
- **Square holes and dashed edges in shadows**: pixel shaders that read their quad's
  neighbours with wave reads; on AMD helper lanes take no part in them.
- **Cube reflections too blurred, wrong materials**: DXIL's `Log` is base 2, and
  normalized buffer codes were one step off.
- **Every ray missed**: the dispatch flag that says counts are threads, not groups.

## Measured and not worth it

- Unordered early pipelines for everything (AMD's compiler crashed).
- Series S profile, smaller textures, a second drawing queue, `ASYNC_SUBMIT` off.
- Mapping pages on sixteen threads: no more pages mapped, frames longer.
- Scalar buffer loads four dwords a call (`DARNER_SHADER_OPT=127`): no gain on this card.
- Wave sizes, fused multiply-adds, fast reciprocals, raw picked buffers, leaving out
  barriers: nothing to 0.1 ms each. Exact RDNA float rules (`DARNER_RDNA_FLOAT`): 0.8 ms.
- Running the console's shader code natively on the card: the Windows driver takes no raw
  code, the two generations differ, and a Vulkan host layer ends at the same compiler. What
  is left to gain from shader code was guessed at under 1 ms.
- An on-screen panel of numbers (`DARNER_PANEL`): it helps finding where a frame goes but
  costs some, so it is off and F3 shows it.

## What is next

1. The preparing thread: split what one submission does over two threads in a row; ask
   for the next submission while this one is sent; view the card's own buffers where fills
   copy them now.
2. The card: small buffers' copies in its own memory (`DARNER_CARD_BUFFERS_MIN_KB=64`,
   after fxceless c36971b2; not measured here yet), and the passes that run for nothing
   without rays.
3. Stalls: 270-660 s of a session were full of frames over 200 ms, almost all while new
   pipelines were made. `darner warm`, and a quarter of the workers for the slow ones.
4. Outdoor flicker: suspected to be one bad indirect record that uses up its list's
   budget, so that every later draw of it is empty. The log's frame line counts them;
   `DARNER_INDIRECT_REST=0` is the experiment.
5. Memory, 40-46 GB private: lists' allocators 9 GB, windows 7, uploads 4
   (`DARNER_MEMORY_MAP=1` lists it).

## The other repositories, compared

Read up to 2026-11-25: Marvisak/VIctory, fxceless/victory-fork, DexNom/VIctory,
Belobug/VIctory-Belobug-AMD, FQY55kai/ZJOU-DARNER. What was taken is in the history,
each commit naming its source. In short:

- Marvisak's commits hardly apply any more; nearly all of what they fix is here, often
  another way. Taken: nearest normalized codes, d16 views, shader model flags.
- fxceless: the base. Newest taken: texture read-back, small buffers on the card, hashes
  over a buffer's own bytes.
- DexNom: thread counts of ray dispatches, cube gradients, joined sparse ranges.
- Belobug: pipeline workers for screen passes, the ambient stand-in's idea, pipeline and
  constant buffer bookkeeping (romainhedouin).
- ZJOU: render targets not set again; some shader corrections are being looked at.

# What was learned on an RTX 5070 Ti Laptop (2026-11-27 to 2026-11-28)

One PC: i9-14900HX, 32 GB, RTX 5070 Ti Laptop 12 GB, Windows 11 26100, Series X profile
(and Series S for the DLSS runs), release and diagnostics builds. Windows are aligned by
index and kept only where `draws/frame` agrees within 5 %, and medians are used, never
means — the same run's own fps average has read 7.76 where its median read 2.44.

## Where a frame goes here

Series X, in the world: **383-410 ms median**. Of it, `preparing` on the submitting thread
161-375 ms, the card 177-290 ms, copying back 57-85 ms, and the three overlap.

Inside `preparing`, the largest single item is a settle waiting for the card — **226-326 ms**
— and a microsecond breakdown by what was read (added while measuring this) shows it is
**all one thing: a fill of upload memory**. The blame line then names the blocker: a fill of
`0x20` bytes waits for shader writes declared over `0x11600000+0xae00000` — 174 MB. That
range is the view's own extent (`descriptor/host.rs` `buffer_copy`), not an over-wide guess,
so tightening it is not available; `DARNER_ROOT_UAV_MB` only bounds the root path and
changes nothing here (310.5 / 334.5 / 341.8 ms at default / 4 MB / 1 MB).

`card_steps.rs` describes the same phenomenon from the AMD side (a 480-byte constant buffer
waiting on eleven skinning dispatches that write through one 174 MB heap view).
`DARNER_FILL_TITLE=1` moves the wait — read-wait 310 -> 226 ms and preparing 236 -> 117 ms
— but the frame median stays at 404 ms: the buckets trade places.

## Five things that did not move this frame, and the numbers

Each of these shortens work the frame does not wait on here. Reporting them so the next
person does not spend the days again:

| What was tried | What it changed | Frame |
|---|---|---|
| Leaving both shadow masks out | GPU -44 ms, fps 5.02 -> 6.46 | interiors and hair go dark, so not a fix |
| Halving the non-hair mask's dispatch | nothing measurable | the switch was not reaching that pass (indirect), retracted |
| Another branch's pipeline group (`-Fast`) | GPU -21 % (389 -> 308 ms) | 2.40 -> 2.40 fps |
| Striping the mapping lock, 4 stripes | GPU -24 %, and submit lock wait 202 -> 23 ms | 2.44 -> 2.36 fps; the win is only in **loading** frames: 499 -> 258 ms |
| DLSS Super Resolution, once the files were complete | 1.00 upscalings a frame, 375 done, none failed | 400 ms against 399 without it |
| The title's own upscaler set lower (`fsrQuality` 2 -> 4) | internal resolution clearly lower | 406 ms against 400 |

The last two make the point best: **lowering what the card renders changes nothing**, so
this frame is not limited by pixel work, and the `on the GPU` figure is not pure execution
time either — it moves with the queue.

## Faults found

- **No DLSS at all, for days, without a word.** `darner.exe upscaler-check` said
  "DLSS NOT supported ... feature missing" against a Streamline folder that had
  `sl.dlss_g.dll` but no `sl.dlss.dll` or `nvngx_dlss.dll`. `darner.exe get-dlss` fixed it
  and the same check then said "DLSS supported, frame generation supported". Worth having
  the check say which file is missing, not just which feature.
- **A MiB count that wrapped.** `DARNER_UPLOAD_QUEUE` parsed a MiB count with
  `mebibytes << 20`, so a large enough setting became a small gate. `checked_mul` now, with a
  test, found by ANDREANIADS reading the pull request.
- **A pad that was never there.** The title's XInput slot asked the system `XInputGetState`,
  which answers 1167 on all four slots for a GameInput synthetic pad; loading
  `Microsoft GameInput\x64\XInput1_3.dll` first makes the pad appear.

## The one lever left

Since neither GPU work nor internal resolution moves the frame, what is left is the
submission pipeline itself: every submission is prepared, sent, waited for and copied back
before the next is looked at (`DARNER_LATE_WAIT` off by default, and its two stages moved
preparing 105 -> 69 ms while the frame stayed put). Two frames in flight end to end —
`settle`, the relay that lands flights, `copied_read`, the queue behind — is the next thing
worth measuring, and the only one of these that can plausibly reach 15 fps at Series X.

# What was learned on an RTX 5080 (2026-11-27)

One PC: Ryzen 9 9950X3D (16 cores, 32 threads), 64 GB, RTX 5080 16 GB (driver 621.24),
Windows 11 26300, NVMe SSD. Series X profile, 2560x1440 output, DLSS Performance, frame
generation off, diagnostics build at `df2daaf`, pipelines made ahead with `darner warm`.
Two runs over the same stretch of the title, from the same save: the opening cutscenes,
then the first stretch of open play and a
minute standing still on it. Run A with the launcher's settings, run B the same plus
`DARNER_BVH_BUILDER=1` (and `DARNER_BVH_TRACE=1`). Figures are the log's ten-second lines;
"steady" is the last 70 s of each run, on the boat, where `draws/frame` agrees within 5 %.

## Without the builder: the card waits for us

| Run A | Median of the run | Steady (boat) |
|---|---|---|
| Frames a second | 35.2 (p10 26.1, p90 45.2) | 34-38 |
| Frame | 28.4 ms | 26-29 ms |
| `preparing` | 21.1 ms | 20-22 ms |
| The card busy, by its own clock | 71 % | 68-87 % |
| Draws dropped without a host pipeline | 127 a frame | 80-90 |

The card is idle 8-9 ms of a frame, and the log names that time as "while the submitting
thread was working (the card idle behind us)". On this card the frame is the submitting
thread's, as on the 7900 XTX.

## With the builder: the cost is on the CPU here, not on the card

| Steady, on the boat | A | B (`DARNER_BVH_BUILDER=1`) |
|---|---|---|
| Frames a second | ~35 | ~23.5 |
| Frame | ~28 ms | ~42 ms |
| `preparing` | 20.5 ms | 31 ms |
| The submitting thread worked | 26.5 ms | 44.4 ms |
| The card busy | 68-87 % | 62-84 % |
| The card idle behind us | ~8 ms | 8-15 ms |
| Copies (frame line) | 10.0 ms, 37 MB | 15.1 ms, 41 MB |
| Copying back (relay) | 5.2 ms | 9.1 ms |
| Landing: merging what was fetched | 1.6 ms | 4.9 ms |
| Landing threads waiting for the title's bytes going in | 1.1 ms | 9.5 ms |
| Draws dropped without a host pipeline | 80-90 a frame | 1 |

On the 7900 XTX the builder cost some 40 ms of the card a frame (`fork-ray-tracing.md`).
On the RTX 5080 the card keeps its headroom and is still idle behind the submitting thread;
what grows is our side of title memory by address (23,810 pages, 1.5 GB in 25 arenas, about
24 pages a frame touched with no copy): copies, copying back and landing. So here 30 fps
with the title's ray tracing is the same problem as 30 fps without it, the submitting
thread, plus about 10 ms of landing and copies.

The 127 draws a frame dropped in run A are 1 in run B: they are passes that need the
builder's pipelines.

## The first minutes with the builder

Run B was made twice; the second time after a `darner warm` that found nothing left to
make (88,605 pipelines known, all made before). Both times the first three minutes of the
cutscenes ran at 1-4 frames a second (frames of 270-930 ms), and both times the boat settled
at the same figures (second run: 21-25 fps, 39-47 ms, `preparing` 27-31 ms). So the slow
start is not pipelines missing from the driver's cache. What the log shows in it:

- The builder unpacking the shipped static structures: 700-1,040 builder dispatches a
  frame, 30-75 MB of packed structures arriving every ten seconds, 500-1,050 pages a frame
  touched that had no copy yet. After about two minutes it falls to 180-280 dispatches.
- Pipelines still being made: about 1,100 in flight at the start, drained after 3.5 min
  (run A, same build and book: about 830, drained in one minute).
- The card 6-20 % busy and, of a 270 ms frame, about 190 ms "while the title had not
  submitted": the title itself is not giving us work then. What it waits for is not shown
  by these lines.

Cutscene audio ran on meanwhile while the picture stood still for seconds (for less time in
the second run). The picture, both times: blown-out light and black patches, more broken
than without the builder; milder in the second run.
## The structures' sizes

Of the copies of dynamic structures `DARNER_BVH_TRACE` recorded, 175 of 2,972 (first run)
and 63 of 2,967 (second) were of a structure whose compacted size it had seen arrive; it saw
each size arrive one frame after it was asked (`0x0 -> 0x21300`). Whether the other copies
used a stale size, or the trace does not tie them to their ask, is not settled by these runs.

## Shaders on 32-lane waves

`darner shaders` with `DARNER_HOST_WAVE=32`: 25,760 in the cache, 225 do not translate:
198 containers without a vertex, pixel, compute or mesh program, 22 wave64 programs with no
wave32 lowering, 5 with a descriptor read only as data. Two of the 22 were created in these
runs (`6b82bc7d22016cb5`, `a10179ab7eda0dc3`, both compute).

# What was learned on an RTX 5090 D (2026-11-28)

One PC: Ryzen 7 9800X3D (8 cores, 16 threads), 48 GB, RTX 5090 D 32 GB (driver 621.14),
Windows 11 28000, NVMe SSD. Series X profile, 3840x2160 output, DLSS Balanced (Preset K),
DLSS Frame Generation 4x (Streamline 2.14.16, NGX 310.9.16), release build at `a4d05e7`,
25,758 shaders translated ahead (`darner shaders`) and 4,010 used pipelines warmed ahead
(`darner warm --used`) on one shared `darner.exe` path so every run hits the same driver
cache.

Three runs over the same outdoor stretch from one early save
(discussion #573), restored from an identical snapshot before each start and driven by the
same 120 s `DARNER_KEYS_FILE` camera and walk sequence. Run A is unmodified `a4d05e7`;
run B adds #666 (splitting `VIEW_SHAPES` out of `VIEWS`, 64-bit `FxHasher` maps and a
read-check in `forget`); run C combines #548 (gating the `Counting` global allocator on
`diagnostics`) with #542 (`DARNER_CARD_AWAKE=0`). All 51 `DARNER_*` switches are identical
across A and B; only `DARNER_CARD_AWAKE` differs in C.

Run A ran first while `host-pipelines.bin` grew from 17 KB to 35.5 MB; runs B and C loaded
the saved 35.5-36.0 MB library at start. To keep first-run library saves out of the frame
comparison, "clean" figures below skip the first 25 s and exclude every five-second line
within 10 s of a library save or with GPU wait >= 1.0 ms (0 pipeline waits >= 50 ms in all
three runs).

## At 4K on a 32 GB card, the submitting thread and locks hold the frame

In this 7,500-10,000 `draws/frame` outdoor stretch at 3840x2160, the card wait reported on
the frame line stays at 0.0-0.2 ms in clean windows (`preparing` 35.9-38.9 ms, `copying
back` 6.9-8.9 ms). In the warm tail (last 100 s of each run), the submitting thread averages
47.6 ms a frame in A, 46.5 ms in B, and 42.8 ms in C:

| Submitting thread work (warm tail, per frame) | Run B (`a4d05e7` + #666) | Run C (`a4d05e7` + #548 + #542) |
|---|---|---|
| Total in submissions | 46.5 ms | 42.8 ms |
| Lists' steps (refreshes inside it) | 24.6 ms (16.7 ms) | 23.0 ms (15.0 ms) |
| Planning steps done on the card | 7.8 ms | 6.7 ms |
| Copies in the card's memory | 7.0 ms | 6.5 ms |
| Asking the write watch | 4.7 ms | 4.2 ms |
| Putting the title's bytes under flights' writes | 3.4 ms | 2.5 ms |
| Sending the lists | 1.5 ms | 1.3 ms |

Roughly 85-88 % of the refresh flushes (6,100-8,400 of 7,150-9,600 per frame) are logged as
"known to copy nothing".

## What moved the outdoor frame (#666 and #548 + #542)

| Clean metric (no library save within 10 s, GPU < 1.0 ms) | A (`a4d05e7`) | B (+ #666) | C (+ #548, #542) |
|---|---|---|---|
| All clean ticks (avg 7,513 / 7,517 / 7,651 draws) | 20.15 fps / 51.1 ms (med 18.60) | 21.78 fps / 47.7 ms (med 19.70) | 22.07 fps / 46.8 ms (med 21.45) |
| Heavy `draws >= 9,000` (avg 9,642 / 9,542 / 9,539) | 18.16 fps / 55.3 ms (max 62.6) | 19.06 fps / 52.5 ms (max 57.4) | 18.93 fps / 53.1 ms (max 57.8) |
| Medium-heavy `7,000-8,999` draws | 17.60 fps / 56.9 ms | 18.77 fps / 53.4 ms | 21.39 fps / 46.8 ms |
| `the views' lock` wait (warm last 100 s) | 38.3 ms / 5 s (max 96) | 18.4 ms / 5 s (max 83) | 29.9 ms / 5 s (max 92) |
| DLSS FG 4x output (warm run average) | 72.3 fps | 80.4 fps | 86.7 fps |

The two changes hit different bottlenecks. In B, splitting `VIEW_SHAPES` and switching
`VIEWS` maps from `BTreeMap` to 64-bit `FxHasher` halves `the views' lock` wait (-52 % in the
warm tail, -51 % over the full run) and gives the largest drop in the heaviest `9,000+`
bucket (-2.8 ms). In C, removing the unconditional `Counting` global allocator from release
builds (#548, paired with `DARNER_CARD_AWAKE=0`) cuts submitting-thread work by 4.8 ms a
frame (-10.1 %) while leaving `the views' lock` at 29.9 ms / 5 s — confirming the lock
reduction in B is independent of library warmth and that B and C are complementary.

## The biggest lock left: the texture queue

In the same outdoor runs, `the texture queue's lock` (`TextureQueue` in
`crates/darner-gpu/src/descriptor/host.rs`) dwarfs `the views' lock` by 6-10x:

- Warm tail average wait: **226.4 ms / 5 s** in run B (73.0 ms pass + 153.4 ms other
  threads, peak **666 ms**) and **277.6 ms / 5 s** in run C (75.3 ms pass + 202.3 ms other
  threads, peak **593 ms**).
- In busy five-second windows, the lock is taken **34,000-78,591 times** (up to 63,666
  `noting a slot's record` calls even with `QueueMarks` skipping ~2.0 million no-op calls).
- Most of the wait (up to 286 ms of 365 ms in a single 5 s window) is recording threads
  piling up behind `due_and_census`, which holds the `Mutex` for **51-70 ms / 5 s** (~200
  calls) scanning `BTreeMap<u32, Waiting>`. Replacing `BTreeMap` with a contiguous dense
  array and `O(1)` index (and separating the cold 40-byte `Checked` tuple from the hot scan
  fields) is an uncontested next target.

## Shaders on 32-lane waves (`a4d05e7`)

`darner shaders` with `DARNER_EARLY_DEPTH=1` on RTX 5090 D (`Wave32`): 25,758 in the
cache, 227 do not translate (198 non-graphics/compute containers, 24 wave64 programs with no
wave32 lowering, 5 with a descriptor read only as data), finished in 155 s on the 9800X3D.
`darner warm --used --jobs 8` compiled 4,010 used pipelines in 567 s (0 crashes, 6 without
a host pipeline; median 202 ms, p90 2,977 ms, p99 10,764 ms, max 19,421 ms).

# Clipping GPU-read-only sub-ranges from shader UAV writes (2026-11-28)

## Cause of the 174 MB heap read-after-write waits

On the console, a title can reserve one virtual placeholder (`MEM_RESERVE_PLACEHOLDER`),
split it with `VirtualFree(..., MEM_PRESERVE_PLACEHOLDER)`, replace each sub-range with
`XMemVirtualAlloc(..., MEM_REPLACE_PLACEHOLDER, protect)` carrying distinct Xbox GDK
`PAGE_GRAPHICS_*` protection bits, and then place a single large buffer and raw UAV across
adjacent regions of mixed GPU protection.

In particular, the 174 MiB (`0xae00000`) heap noted above spans a 27 MiB (`0x1b00000`)
prefix allocated with `PAGE_GRAPHICS_EXECUTE_READ` (a CPU-written constant/upload ring)
followed by 147 MiB (`0x9300000`) allocated with `PAGE_GRAPHICS_READWRITE`. Previously,
`XMemVirtualAlloc` returned early on `MEM_REPLACE_PLACEHOLDER` without recording GPU
protection bits, so binding a raw UAV over all 174 MiB declared the read-only 27 MiB prefix
as shader-writable. Every CPU upload-buffer fill reading from that prefix then either
stalled waiting for in-flight submissions or was diverted into `card_steps` (~4,000-7,500
fills/frame).

Tracking `PAGE_GRAPHICS_READONLY`, `PAGE_GRAPHICS_EXECUTE`, and
`PAGE_GRAPHICS_EXECUTE_READ` (without `PAGE_GRAPHICS_READWRITE` /
`PAGE_GRAPHICS_EXECUTE_READWRITE`, and excluding `PAGE_GRAPHICS_NOACCESS`, which is passed
on empty placeholder reservations) in `xmem.rs` and subtracting those intervals in
`Shadow::shader_writes` (`DARNER_GPU_RO_SKIP`, on by default; `DARNER_GPU_RO_SKIP=0`
disables) clips only the 27 MiB read-only prefix while leaving the 147 MiB writable suffix
and explicit `CopyBufferRegion` destinations (`Shadow::gpu_writes`) untouched.

## Verification and RTX 3080 A/B measurements

One PC: Windows 11, NVIDIA GeForce RTX 3080 10 GB (driver 621.14), Series X profile,
2560x1440 output, release build, warm shader/pipeline cache (`0` pipelines compiling),
frame generation off, identical scripted startup/cutscene/world sequence (115-120 s per
run).

- **Verification (`DARNER_GPU_RO_CHECK=1`, diagnostics build):** leaves full UAV ranges
  declared and checks every flagged 64 KiB piece in `CardPlan::check_gpu_ro` against
  recorded GPU-read-only ranges. **0 warnings** across boot, menu, cutscene, and gameplay
  (~320 compare passes/frame).

### DLSS Performance (2560x1440 output, 1280x720 internal — CPU/submission-bound)

| Metric (3D world & cutscene) | `DARNER_GPU_RO_SKIP=0` | `DARNER_GPU_RO_SKIP=1` | Change |
|---|---:|---:|---:|
| Median FPS | 20.80 | 24.15 | +16.1 % |
| Median frame time | 48.00 ms | 41.45 ms | -6.55 ms |
| Steady gameplay (~5,050 draws/frame) | 21.7 fps (46.0 ms) | 24.6-25.2 fps (39.8-40.6 ms) | +15-16 % |
| Total DLSS frames rendered (115 s) | 1,547 | 1,828 | +18.2 % |
| Submit-thread `preparing` (median / late) | 44.30 / 49.0 ms | 40.00 / 35.5 ms | -4.3 to -13.5 ms |
| `waiting for flights` (median / gameplay) | 2.90 / 8.6 ms | 0.90 / 0.4-0.6 ms | -69 % to -94 % |
| `planning card_steps` (median) | 3.10 ms | 1.60 ms | -48.4 % |
| `card_steps` fills/frame (median) | 3,986 | 1,023 | -74.3 % |
| `merge_under_writes` (median) | 2.30 ms | 1.50 ms | -34.8 % |
| Card upload ranges/frame (median) | 16,383 | 4,855 | -70.4 % |
| Card pieces compared/frame (median) | 6,421 | 5,555 | -13.5 % |
| GPU-read-only UAV bytes clipped (median) | 0.0 MB/frame | 206.4 MB/frame | — |

### Native 2560x1440 (`--dlss off` — heavily GPU-bound in 5,000-draw scenes)

| Metric (3D world & cutscene) | `DARNER_GPU_RO_SKIP=0` | `DARNER_GPU_RO_SKIP=1` | Change |
|---|---:|---:|---:|
| Median FPS | 13.70 | 14.50 | +5.8 % |
| Submit-thread `preparing` (median) | 75.60 ms | 65.00 ms | -10.60 ms (-14.0 %) |
| `waiting for flights` (median) | 35.70 ms | 20.50 ms | -15.20 ms (-42.6 %) |
| `planning card_steps` (median) | 4.50 ms | 2.40 ms | -46.7 % |
| `card_steps` fills/frame (median) | 6,499 | 1,510 | -76.8 % |
| Card upload ranges/frame (median) | 3,462 | 656 | -81.0 % |

- **Window and taskbar icon** (`DARNER_ICON`; on by default, `0`: off). At the first top-level
  window a worker thread reads the logo files the user's own `MicrosoftGame.config` names in
  `ShellVisuals`, scales them with WIC to the DPI-correct big and small icon sizes and posts
  `WM_SETICON`. `DARNER_ICON=<file.ico|file.png>` uses that file instead. Nothing of the
  title is stored in the repository. Not yet checked in a run (title bar, Alt+Tab, taskbar).

- **Title bar follows the system theme** (`DARNER_DARK_TITLE`: unset/`auto` follows the apps
  setting, `1` always dark, `0` off). Sets `DWMWA_USE_IMMERSIVE_DARK_MODE` at the first top-level
  window and again on a live theme switch. Not yet checked in a run.

## Warm once per translator (DARNER_WARM_SHARED=1, off by default)

Every new worktree re-warmed ~4,250 used pipelines (about 6.5 min) because the warm mark hashed the running darner.exe path. With DARNER_WARM_SHARED=1, `warm --used` also stores what it makes in host-pipelines.bin, marks each pipeline done only after a save that holds it, and the mark leaves the program path out (translator, driver, samplers, card only). A second worktree on the same cache folder with the same translator then finds every mark and the library and makes nothing. Not measured yet.

- `DARNER_KEY_STICK_MENU` (0.1..1.0, unset/invalid = 0.5; `1` = the full push, as before; F1 "MAP KEY SPEED", live): keys give a full stick push (1.0), far too fast for moving the map selection. While `mousehook::is_menu_or_paused()` is true the stick values that keys produce (the fixed key map; in the legacy mouse and keyboard sampler only the left stick, its right stick is the mouse) are multiplied by the factor. Real gamepad sticks, `DARNER_MOUSE_STICK`, triggers and buttons are untouched; on foot nothing changes. Read in `gameinput.rs` (`scale_key_sticks`) through `darner_gpu::key_stick_menu()`. Played on a local build of the first version of this change (2026-12-01, RTX 2070 SUPER, Series S, mouse and keyboard; one player's impression, not measured) at 0.4 and at 0.5: the map works with it, and 0.5 felt best, so 0.5 is the default.

## Preload window mark shared (DARNER_WARM_SHARED=1, off by default)

Refs #128: with DARNER_WARM_SHARED=1 the preload window's own mark (`warmed/<hash of darner.exe>`) is also by content (`warmed/shared-<hash of translator id, card, driver>`), so a new build or folder on the same cache no longer opens the window again; the host library's presence still decides (`needs_pipelines`). The exe path stays in the marks when the switch is off: the driver (NVIDIA) keeps its own compiled pipelines by program path. A new darner.exe that finds the shared mark skips the whole preload (translate, `warm::run`, `into_library`) and gets only the shared pipeline library (the early, slow pipelines); the other pipelines are built in game on first use, possible hitches. Not measured yet.

## NIS sharpening after DLSS (DARNER_SHARPEN=0..1, off by default)

- DLSS's own sharpness has done nothing since DLSS 2.5.1, and NVIDIA points developers to NVIDIA Image Scaling instead. `DARNER_SHARPEN=<0..1>` runs NIS's NVSharpen (sharpening only, `NIS_SCALER=0`, same size in and out; the SDK's MIT shaders unchanged in `crates/darner-gpu/src/sharpen/`, `NVSharpenUpdateConfig` ported to Rust) on the texture DLSS just wrote. It is recorded in the title's list right after the DLSS evaluation, so it comes before the title's tone mapping, before its interface plane is drawn and composed, and before frame generation tags its inputs at the present. Frame generation therefore gets the sharpened scene and never a sharpened interface. 0 or unset: nothing is recorded. It does nothing without DLSS. It is live through the F1 menu's SHARPEN (NIS) on the PICTURE page (OFF/0.2/0.35/0.5/0.7/1.0, saved at once) and through `DARNER_HOT_AB`.
- The DLSS output here is linear HDR (format 10, R16G16B16A16_FLOAT, `hdr=true` in the "DLSS: upscaling recorded" line), not the display-referred colour NIS asks for. Float outputs therefore use NIS's HDR linear mode (`NIS_HDR_MODE_LINEAR`, which also takes scene-referred linear input) and UNORM outputs use the SDR mode; `DARNER_SHARPEN_HDR=0`/`1` forces one or the other. The tone mapping is unchanged. Not yet run in the game: how strong a value looks after the title's exposure and tone map, the cost (one output-sized copy and one dispatch per upscaling, plus 16 MB of card memory at 1080p RGBA16F), and whether frame generation shows artefacts with sharpened input are all unmeasured. Log lines: `DARNER_SHARPEN: NIS NVSharpen on the DLSS output ...` at the first upscaling with it on, then the compile result (compiler, ms) and `first upscaling sharpened`.
- NIS moved behind the tone mapping (sharpen.rs `at_present`; `DARNER_SHARPEN_AT=dlss` = as before): on Series S the scene plane (R8G8B8A8_UNORM at 2560x1440 in the log of 2026-12-02) is sharpened at the present into one of three textures of ours, which the composer shows under the interface and frame generation gets as the colour without it. With one plane (Series X) the pass stays on the DLSS output: the interface is in the plane already. `DARNER_SHARPENER=cas` runs AMD's CAS (sharpen/cas.hlsl) there instead; `DARNER_SHARPEN` goes up to 2 (past each filter's own most). All off by default (`DARNER_SHARPEN` 0). Played on 2026-12-03 on a branch that carries it with other changes (RTX 2070 SUPER, Series S, DLSS: NIS and CAS at the present, amounts to 2.0); this branch alone was not run in game.

## DLSS upscaling: camera planes in order (DARNER_DLSS_PLANES_ORDER=1, off by default)

- `DARNER_DLSS_PLANES_ORDER=1` (from stasadance's PR #3743 on the old GitHub repo, commits a48d4df058 + 29cdc4af46; that PR had no switch): the upscaling constants take `plan::Camera::planes_in_order()`, as frame generation already does (streamline.rs), through `plan::Camera::for_upscaling`. The title names the far plane first (near 10000, far 0.05, inverted depth); as named that made an endless projection from 10000 on, and DLSS linearised depth against it. Off: the planes as named, as before. With it on, the upscaling constants (render size, jitter, motion-vector scale, reset, near, far) are logged 8 in a row every 240 upscalings. Read through `asked_for!`. Unit test for both sides (plan.rs). Our earlier local copy of this change was kept on by the user after playing (2026-11-30, RTX 2070 SUPER, Series S, DLSS Performance; one player's impression, not measured); not yet compared in the game on Darner.

## Long-frame lines (DARNER_LONG_FRAMES=1, off by default)

- A frame of 50 ms or more gets one `long frame` line with its time split into submission preparing, GPU wait, title copy (ms, MB) and texture refresh (ms, MB hashed), so the lines around a hitch say what it was. At most 5,000 lines a run. Off: one load a frame; on: twelve relaxed loads and an uncontended lock, no allocation, a line only for a long frame. Off by default because at ~17 fps most frames are over 50 ms. Code: `crates/darner-gpu/src/host/gaps/long_frame.rs` (counters are private to host.rs, which is over the policy size limit). Port of lobomfz/VIctory-xmem PR #258 (author Jojonobody2); not checked in a run.

## Radial wheel held with right mouse in the driver seat (DARNER_WHEEL_HOLD=1, off by default)

- With the native mouse on, right mouse in the driver seat is the left shoulder (`overlay_mouse_mapping`), and the left shoulder is dropped once the radial wheel is active. Held right mouse therefore opened the wheel, released it, and opened it again: the wheel opened and closed in a loop. `DARNER_WHEEL_HOLD=1` keeps the left shoulder pressed while right mouse stays down after the wheel opened (`wheel_hold_step`), until the button comes up. Read once. Only the driver seat; the other seats and the pad are unchanged.

## Texture LOD bias for the title's samplers (DARNER_MIP_BIAS, off by default)

- Under DLSS the scene is drawn at a fraction of the display size, so the title's mip levels are chosen for the small picture. NVIDIA's DLSS Programming Guide (3.5) asks for `NativeBias + log2(render width / display width) - 1.0`: -1.585 for 720 to 1080, -2.0 for 720 to 1440, -2.585 for 720 to 2160. If that flickers, the guide says not to go above `log2(render/display)` (-0.585 / -1.0 / -1.585). DXVK (`d3d11.samplerLodBias`) and OptiScaler (`MipmapBiasOverride`) also add to the title's bias.
- `DARNER_MIP_BIAS`: unset/empty = the title's own bias, descriptors untouched; `auto` = the guide's formula (only while DLSS is on, from the last upscaling's render and output widths, else the asked mode's scale); `auto-soft` = `log2` only; a number = that offset. The offset is added to the title's own bias and the sum clamped to the D3D12 range. It applies to dynamic samplers (`CreateSampler`/`CreateSamplerX`, `mip_bias.rs`, called where `descriptor/host.rs` writes them); comparison, min/max reduction, flat LOD range (no mip filter or `min_lod >= max_lod`) and point-filtered samplers keep the title's bias. Static samplers in root signatures and the pipeline cache keys are not touched. Live (F1 PICTURE, TEXTURE LOD BIAS): new samplers follow at once, existing descriptors are not rewritten, so the full effect comes at the next start.
- Log lines: `DARNER_MIP_BIAS: <mode>; offset now ...` when the first sampler is made with it on, and one summary after 30 s or 256 samplers: a histogram of the title's own biases and how many samplers were changed or kept, by reason (tells whether the title already biases for its own upscaler). Unit tests cover the offset math, the kept kinds and the menu row. Not yet played: untested in game, nothing measured; the values above are NVIDIA's, not ours.
- Frame-rate cost (issue #121, one report): RTX 4070 Ti, "2K RES" output (the reporter's wording), "SERIES X", DLSS Performance, frame generation x3: median 21.5 fps with `auto` vs 23.5 fps off (24.6 on a build without the setting), so about 2 fps (9 %) for `auto` there; the runs were not identical (the reporter waited at a spot for a minute in some of them, which they say raises the median), so treat the size as rough. One machine, not our measurement; the README row and the F1 help say so.

## Per-start switches from the PC (DARNER_AUTO_SWITCHES, off; =1 turns it on)

- `darner play` works out two engine switches at every start from `darner_gpu::rig::per_start`, copying `scripts/play-rig.ps1`'s rules with the same thresholds: `DARNER_TEXTURE_ROOM_PERCENT` = 100 x (0.933 x card memory - 2300 MB) / (0.933 x card memory), rounded down, held to 80..90, set only above 80 and only with frame generation at 2x or more (a 16 GB card: 84); `DARNER_PIPELINE_WORKERS` = 2 under 26 GB of commit free, 4 under 32 GB (rounded to 0.1 GB), nothing above. They sit above the built-in defaults and below the settings file and `--set` (a value of the player's wins and the start says so), are printed one line each with the reason, never written to `darner-settings.txt` (so the settings-version question never offers to remove them), and listed by `darner rig` under "per start (not saved)". Evidence is play-rig's: one RTX 4080 16 GB, two runs; nothing here is measured on other cards. Off by default (owner's rule, 2026-12-03: the recommended settings are offered once at the first start from a console, `darner play`'s yes/no question, and never applied again unasked; the answer is kept as `DARNER_MENU_AUTO_OFFERED=1`); `DARNER_AUTO_SWITCHES=1` in the settings file or `--set` turns the per-start picks on.

## Preload saves its pipeline library in chunks (DARNER_PRELOAD_SAVE_EVERY=<seconds>, off by default)

- `warm::into_library` (the last step of a preload) made every early and slow pipeline and saved the host pipeline library only once, at the end, so a pass stopped by Play now, Quit or a crash lost all of them (a pass took 850 to 900 s for ~7,500 pipelines in logs of 2026-12-02). With the switch set, a thread saves the library (`known::keep_library`, the same save a run makes) every that many seconds (at least 30) while the workers go on; the workers' stores wait for the seconds a save takes. A pipeline that is in the library is loaded in milliseconds by the next pass, so the library is the mark: no done marks are written there. Seconds and not a count, because a save writes the whole file (1 to 2 GB) however few pipelines were added. Not yet measured in a stopped pass; the cost of a save at 2 GB is not in the logs.

## Reflections: the opaque miss program runs under the stand-in (DARNER_RAYMISS_ESTIMATED=1, off by default)

- `DARNER_RAYMISS_ESTIMATED=1` (read once, `draw.rs` `sky_miss_left_out` / `miss_left_out`, unit test `miss_tests`; port of BaRian29's fork commit 5c212d21b, fork PR #3580, where it was on whenever the stand-in was): the opaque layer's dispatches of the reflections' miss program run again while the reflection stand-in follows them (`DARNER_AMBIENT_SPECULAR` set: `ambient::specular_on`, and `ambient::on(Role::Miss)`; BaRian29's version asked only the latter, which `DARNER_AMBIENT` alone makes true). They are left out for the sky's light they give each ray (the white grain on floors at a grazing angle, 2026-11-27); with the stand-in that light is replaced by the estimate along the reflected direction, so the grain's cause is gone, while leaving them out keeps earlier frames' bytes in the texels no screen-space pass resolves. BaRian29's frame capture (2026-11-29, RTX 4070 Ti SUPER, Series S) showed colour noise over a convex mirror and glowing blue patches on a cell floor from them, and a run with the program kept had a clean mirror, floor and glass. Does nothing without `DARNER_AMBIENT_SPECULAR` (off in darner.exe, whose stand-in reflections took garbage colours). It changes no shader and not the shader cache key. Not run in the game on this base.

## Exposure offset in the plane composer (DARNER_EXPOSURE=<EV, -2 to 2>, off by default)

- The composer multiplies the scene plane's linear light by 2^EV before the interface is blended: gamma 2.2 decode, scale, encode and clamp in the SDR branch (before GRAY SHADOW LIFT), PQ decode, scale, encode and clamp in the HDR10 branch. It is an output-side offset only: the game's auto exposure and its adaptation speed are untouched (the game has already exposed the plane it presents), so a dark room stays as slow to brighten as before. Highlights the game clipped stay clipped, and the SDR plane may be 8-bit, so a large positive step lifts banding too. It applies on every present path: with an offset set, a whole plane that would be copied is drawn instead (a linear float plane, and the packed float planes, by the single-plane shader as a plain unclamped multiply, or PQ decode, scale, encode on an HDR10 output; any other by the plane composer), so the cost is one draw only while it is on. Unset or 0 leaves the shader path as it was (a scale of 1; the SDR branch is skipped). Not measured on a card: the pass was already running, one multiply per pixel.

## Resuming a stopped preload (DARNER_PRELOAD_RESUME=1, off by default)

Play now, Quit or a failed preload process leave no `warmed/<hash>` mark, so the next start opened the window again with no hint of how far the last one got (Refs #128). With the switch on, such a stop writes `warmed/<hash>.partial` (temporary file, then rename): the step (1 files, 2 pipelines, 3 library), the count done and the step's total, as the window's own parser read them from the preload's lines, and whether the last line (library saved) was seen. The next start reads it: a record with the last line seen writes the mark and opens no window; any other record opens the window and says "resuming: N files/pipelines were left". It is not a recount: a step whose count is complete still has the steps after it, so no count is claimed then, and `finished` is only claimed after the library was saved. Counting what is left exactly needs every pipeline named (`known::names`), which costs about what the preload's own first lines cost; the work itself already goes on from `warm-done.txt`. Skipping files translated by an earlier run is a separate change. Not measured in a game yet.

- If the preload's process fails after the library-saved line, `finished` is true and the next start skips the window. That is right: the library was saved. Follow-up once #153 (`DARNER_WARM_SHARED`, marks beside the shared library) is on main: the record should sit beside whichever mark `window_mark` returns, with a test with both switches on.

## Skipping title files a preload finished (DARNER_PRECOMPILE_SKIP_DONE, off; =1 turns it on)

- A restarted preload with every shader already stored still takes about 24 s in the shader phase (logs of warm restarts): about 17 s before the first 1000 shaders are counted, which is reading and scanning the title files, and about 7 s for the 25770 stored-translation lookups (0.25 ms each). With the switch on, `precompile` appends a line (size, modification time, path) to `shaders/precompiled-<first 16 hex of the key>.txt` as each file finishes cleanly, and skips files whose line matches. The key is `darner_gpu::shader_cache::build_key` (translator, shape switches, host); the list's first line holds the whole key and the cache's generation (`pruned-at` in the cache folder, written by a prune that removed entries), so a prune voids every list made before it, also one another process still writes. Clean means no shader of the file failed or panicked, none it shares with an earlier file did (the shader is not translated again there), and every translation was stored (`shader_cache::unstored`); a file that is not clean is read again every run. A list is created with `create_new` or written beside and renamed over, never truncated, one list for each key, so concurrent preloads of different keys do not meet. Not covered: a concurrent preload skips, in its current run, files it read from the list before another process pruned. The summary line now says how many shaders were new and how many came from the cache. Not measured with the switch on; the saving is the file-reading part only.

## Preload keeps its done marks across a translator change (DARNER_PRELOAD_KEEP_MARKS=1, off by default)

- `clear_stale_in` deleted `pipelines/warm-done.txt` whenever the translator changed (#128), though the marks are named by the translated code, root signature and graphics state (`known::names`) under a fingerprint without the translator (`known::made_for`), so every pipeline was made again. With the switch, that file stays: a pipeline whose translation changed has a new name and is made, one that did not is skipped, and the driver's cache (by content) answers for it. `warm-bad.txt` (keyed with the translator), the library and `shaders/` are deleted as before; with `DARNER_WARM_SHARED=1` the marks are deleted too (they mean "stored in the library"). Not measured: the saving is the redo of unchanged pipelines on the first preload after an update.

## Preload schedule: slowest first, chunks handed out (DARNER_PRELOAD_SCHEDULE=1, off by default)

- A cold preload's pipeline compiles hold a tail: ~6 % of the pipelines take ~70 % of the compile time (per the data in #128), and `warm::into_library` (the last step) gave each thread a fixed stripe (`skip(t).step_by(threads)`), so the end of a pass ran 8, then 2, then 1 compile (1 to 2 min in logs of 2026-12-03). With the switch set, the pipelines `slow-pipelines.txt` has a time for (1 s or more) go first, longest first (a stable sort: ties and the unknown ones keep their old order after them), and `into_library`'s threads take the next chunk (4 slow ones, or 64 others, because `known::make` reads the pipeline book at each call) when they are free. Step 2 (`warm::run`) keeps its early-first order and its 40-pipeline chunks, and sorts slow first inside the early group and inside the rest. Off: the old order and stripes. The tail should shrink; not measured: its length, the total time and the memory peak with it on (the longest compiles then start together).
- **Preload window, early set first (`DARNER_PRELOAD_EARLY_FIRST=1`, off by default).** The window passes `--all` (77k to 89k pipelines; about 6 % of them carry about 70 % of the compile time). With the switch it passes `--used` (the early list, ~7.5k pipelines with the slow ones) when `early-pipelines.txt` has enough entries, else `--all` as before; the rest is made by the game when it first draws with it. The done mark means "the preload this start asked for finished". `--used` 28 to 31 min on an 8-core PC (3 runs, one near-cold); `--all` 47 min, one reporter's run on a Ryzen 7 8845HS (#128); not measured on our PC. Not yet measured with the switch; in-play compiles for the remainder (68 to 77 a session without a full preload, #250) are the cost. Phase 2 (background fill at idle priority) is not built.

## Preload load limit and pause (DARNER_PRELOAD_CONTROLS=1, off by default; DARNER_PRELOAD_LOAD=<percent> start preset)

- Refs #288. The preload's window gets 10 / 50 / 80 / Max and Pause/Resume (`preload_gate`): a cooperative gate that each step asks before taking new work (the next shader in `for_sources`, the next 40-pipeline chunk before a `darner warm` child starts, the next pipeline in `known::make`'s callback). A limit of p % lets `max(1, ceil(p x threads / 100))` of a step's threads work; the rest park (100 ms sleeps). Running work always finishes, and a parked step 2 thread has no child running, so the 180 s silent-child watchdog never times a paused preload. A job-object CPU cap was left out: it cannot pause without the watchdog killing and blaming running children. Not measured: how far a limit lowers the CPU use of a real preload, and how long a step 2 child takes to drain after a lower limit.

## Legacy multiply tests min(|a|,|b|) (DARNER_LEGACY_MIN=1, off by default)

- The legacy multiply (`0 x anything = 0`) tests the one factor known finite alone (`a == 0 ? 0 : a * b`). `DARNER_LEGACY_MIN=1` tests `min(|a|,|b|) == 0` for every factor pair, the form Mesa's NIR folds into one `v_mul_dx9_zero_f32` (from lobomfz/VIctory-xmem PR #257, Jojonobody2; their RADV numbers: 13,918 to 13,626 instructions in one program, not measured here). The zero is +0 in every case, where the one-factor form could give -0. Part of the shader cache key (switch list in `build.rs`), so changing it translates every shader again. Off: output identical to before. Gain on NVIDIA and Windows AMD drivers unverified.

## Reflections: the left-out miss program's image cleared (DARNER_RAYMISS_CLEAR=1, off by default)

- `DARNER_RAYMISS_CLEAR=1` (read once, `draw.rs` `clear_miss_image`; port of a fork commit by Leonard Wernke, accfd9fe0, fork PR #3631, its reflection part only; diego's fork commit ab37f19a7, fork PR #3411, is the same fix with a compute pass of its own and was on by default there): without the ray-tracing structures the reflections' miss program writes the texels of every ray the screen-space passes resolve nothing for, and the resolve after it writes only where it finds something. Since the opaque layer's dispatches are left out (`DARNER_RAYMISS_KEEP` unset), those texels keep what the memory held: earlier frames' bytes, or another render target's where targets share memory (`DARNER_ALIAS_TARGETS`), fed back frame after frame through the half-size image the next frame resolves from. The forks saw coloured blocks, glitter and white frost on glass while the transparent layer's program was left out too (upstream #309 brought it back: main's `sky_miss_left_out` leaves the opaque program out only when no rays are found, i.e. RT off); the opaque layer's leftovers would show on glossy opaque surfaces (car paint, chrome, floors), which may be what #74 shows, unconfirmed. With the switch, the image a left-out dispatch would have written (`ambient::MISS_LIGHT`, else the first 2D R11G11B10 image among its tables' views) is cleared to zero with the existing UAV clear (`list::clear_uav_on_host`), in the direct and the indirect dispatch path: no reflected light there instead of old bytes. It changes no shader and not the shader cache key. Not run in the game on this base; the forks' runs were on their own builds (diego: glitter in every shot without the clear, clean glass with it, 71.3 against 71.0 ms).

## Reflections: the rays' image filled with the light around (DARNER_AMBIENT_SPECULAR_FILL=1, off by default)

- `DARNER_AMBIENT_SPECULAR_FILL=1` (read once, `ambient.rs` `fill_asked`, used in `draw.rs` `ambient` and `sky_miss_left_out`; port of the fill in advxrsary's fork commit dd8979582, fork PR #4347, where it was on by default; that commit's cap on a window's share of the room's light in the diffuse stand-in is not ported): with the reflection stand-in on (`DARNER_AMBIENT_SPECULAR`), every dispatch of the reflections' miss program for opaque and transparent surfaces is followed by the existing depth-less pass (`ambient::without_depth`, so far only for `DARNER_AMBIENT_SPECULAR_BOUND=1` where the tables hold no depth), which gives every texel of the rays' image the light around, without a direction, in place of the estimate along the reflected direction; and the opaque layer's program, left out otherwise, runs. The rays' image is written in tiles and only the miss program writes those of rays that found nothing; left out, they kept earlier frames' bytes (pieces of other views, black blocks), read by glossy surfaces as a shimmer moving with the camera (advxrsary's capture, 2026-11-28); the estimate along the reflected direction makes its normals from the depth and is itself the grain on floors at a grazing angle. Water's dispatches stay as they are. It changes no shader of the title and not the shader cache key. Not run in the game on this base.

## Indoor air held to the surface seen (DARNER_AMBIENT_AIR_ROOM=1, off by default)

- `DARNER_AMBIENT_AIR_ROOM=1` (read once when the stand-in's passes are made, `ambient.rs` `air_room_asked`, a define of the air pass `clear_air`; port of dheerajc8073's fork commit 23e8243c3 for old GitHub issue #1395, where it was unconditional): the air pass that follows the title's local-light inscattering volume (`DARNER_AMBIENT_AIR`, 1 in darner.exe) caps each slice at `air` times a mix of the room's light (`cells[CELLS]`, the last seconds' mean) near the camera and the light of the surface seen in that direction far away. Near the camera that is the room mean alone, and in a dark interior whose mean a menu's white text, a lamp or the outdoors raised, the near air may glow up to it: a milky green veil over dark rooms, garages and the wardrobe and mod-shop menus with ray tracing off. With the switch the near end is the lesser of the room's light and the surface's (`min(room, seen)`), so the air in front of a dark wall cannot outshine it, and towards a bright window the cap still rises to the window's light with distance (outdoor haze and sunbeams stay). Unit tests: `clear_air_cap_bounds_dark_interiors` (the sum on numbers) and `the_passes_compile` (the pass with the define). A host pass of ours, not the title's shaders: it does not change the shader cache key. Not run in the game on this base.
