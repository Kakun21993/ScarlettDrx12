# Roadmap and plan: CPU cost per draw, memory model, ReBAR

For the next agent working on this branch (`rebar`). Read this first, then the module docs it names.

## Goal
- **First milestone:** 16.67 ms a frame (60 fps) in Series X mode on an RTX 5080 / i9-13900K.
- **Then:** the card at its power limit (about 360 W).
- **The real target is cost per draw.** Standing still the game draws about 5,700 draws plus 1,000 to 2,000 dispatches a frame. Moving through the city it draws far more (10,000 to 20,000).
- **Measured fit over 93,000 frames:**

  | | fixed cost | per draw or dispatch |
  |---|---:|---:|
  | frame | 14.1 ms | 1.47 µs |
  | submitting thread | 7.6 ms | 1.25 µs |
  | card | 12.0 ms | 0.83 µs |

  The list-translation threads spend about 17 µs of CPU per draw; a native PC game spends 1 to 3. Fix the per-draw cost, not only the standstill frame.

## Rules that kept this work honest
- **Defaults:** every change goes behind its own switch, off by default. Make it a default only after someone has looked at the picture.
- **Judging changes:**
  - Judge a change by its own timers and counters, not by frame-rate differences between single runs.
  - Run-to-run noise at standstill is about ±1 to 2 ms on the median frame.
  - Compare means and the long-frame tail (frames over 40 and 100 ms) as well as medians.
- **New exe folders:** the first run of an exe from a folder it never ran from compiles pipelines (`pipeline library: slow load` lines). Leave such runs out.
- **The full `darner-gpu` test suite opens small Darner windows on screen.** Prefer filtered tests (`cargo test --release -p darner-gpu --lib <filter>`).
- **Builds:**
  - ThinLTO for compile checks and counting runs (about 1 minute): `CARGO_PROFILE_RELEASE_LTO=thin`, `CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16`, its own target dir.
  - Fat LTO for anything timed.
- **Before moving any memory to the card,** find every CPU reader of it. A CPU read of card memory the CPU maps costs about 1 µs. `rebar_pool::by_site` (via `#[track_caller]`) names the readers by source line in one run.

## Where things stand

### Done: 1e, the write-combined pool in ReBAR (`DARNER_REBAR_POOLS=1`)
Code and design: `crates/darner-gpu/src/rebar_pool.rs` (module doc). In short:
- **The pool.** The game reserves and commits one write-combined pool at once (2.2 GB at `0xd80400000` in the known build). It becomes a `GPU_UPLOAD` heap whose CPU mapping is steered to the address Darner picks.
  - **Steering:** reserve every other free stretch at least as large, `Map`, release the reservations.
  - **What goes away:** the game writes where the card reads, so there are no copies, write watch or refresh for it.
- **Card side.** Buffers and windows in it are placed in the heap (`PlacementBacking::RebarPool`, `port.rs`).
- **Darner's CPU never reads the pool:**
  - textures are detiled by the card from it (`gpudetile::record_from`);
  - texture read-backs are retiled by the card into it (`gpudetile::record_tile`, `texback`);
  - fills and title copies into it are done by card steps (`host/card_steps.rs`, `Src::Pool`, `To::Pool`);
  - the rest goes through one batched card copy to a read-back ring (`rebar_pool::read_via_card`).
- **DirectStorage** decodes into RAM, then copies into the pool (`dstorage.rs`), because inflate reads back its own output.
- **Fixed on the way:**
  - a start-up lock order (`rebar_pool::warm`, before the title-window gate);
  - a quadratic walk over in-place placements on every remap (`shadow.rs`, `Placed` index by address).
- **Measured against the same exe with the switch off:**
  - write-watch asking 3.2–3.5 → 0.9–1.0 ms a frame;
  - submitting thread about 2 ms less;
  - median frame 1 to 3 ms less.

### Ported: CNF-Larp hook infrastructure (nothing installed yet)
Ported from [CNF-Larp](https://git.gtahub.st/recklessfish/CNF-Larp) (GPL-3.0-or-later), credited in the README and in each file:
- `darner-loader/src/detour.rs`: entry detours with a callable original;
- `darner-game/src/hooks.rs`: the hook table for the known build.

Both projects key the game executable by the same BLAKE3 hash. `DARNER_HOOKS_CHECK=1` reads every hook's entry bytes and compares them: 165 of 165 match. It writes the result to `%LOCALAPPDATA%\darner\logs\hooks-check.txt`.

### Measurement switches
- `DARNER_POOL_CENSUS=1`: per pool, its size, remaps and aliasing, write-combined bytes, bytes copied, write-watch asks. `DARNER_POOL_READS=1|2|3`: sampled no-access pages count the CPU's first touches per pool, by the game's code or ours.
- `DARNER_REF_STATS=1`: descriptor tables and buffer references per frame.
- Ignored tests:
  - `memprobe_rebar`: VA limits, views over huge buffers, tile mappings onto each heap kind, `UpdateTileMappings` cost, latency per backing, steering, CPU speed on ReBAR;
  - `indirect/lookup_bench`: what a shader memory access costs per lookup form;
  - `indirect/mesh_bench`.

### Key measured facts (RTX 5080)
| fact | value |
|---|---|
| one reserved buffer, largest | 2^40 − 11.5 GiB |
| table SRV views | under 2 GiB, must end below 4 GiB |
| table UAV views | reach 4 GiB − 4, start at most 16 GiB in |
| root views | work anywhere |
| `CopyBufferRegion` into a reserved buffer at 4 GiB or more | does not land; use 4 GiB windows |
| tiles onto heaps opened on PC memory | refused (device removed); untiled placed buffers work, at about 920 ns a dependent load |
| tiles onto DEFAULT / `GPU_UPLOAD` | fine, 132–150 ns a dependent load |
| `UpdateTileMappings` | about 12 µs a call, about 2 µs a scattered tile in a batch |
| CPU on `GPU_UPLOAD` | writes 10.7 GB/s; reads about 1 µs each, whatever the method |
| card copy to read-back | 26 GB/s |
| shader buffer access, dependent chase | table view 152 ns; 4 GiB window 173; today's directory lookup 204; record loaded before every access 237 |
| the game's CPU reads | the ReBAR pool almost never; the CPU-side physical-page window `0x180270000` often; the card-facing window `0x780270000` never |

### Where the frame goes now (standstill, ReBAR on, medians)
- **Submitting thread:** about 20 ms worked. Of it:
  - preparing 15 ms: copies to the card 9 ms (about 21 MB a frame, mostly the card-facing window); copying back 6 ms (the relay landing the card's writes);
  - write-watch asking 1 ms.
- **Card:** about 18.5 ms of lists.
- **The frame** is the longer of the two, plus the hand-offs: about 23–25 ms.

## Open problems
1. **Bursts of 100+ ms frames in some ReBAR runs.**
   - The relay's landing time doubles in them. Lists then count as "in the air" up to the 512 cap while the card idles, and the game spins on fence values the relay hasn't signalled yet.
   - The `shadow.rs` placement index made them rarer, but they aren't gone. `DARNER_RELAY_LATE_RELEASE=1` didn't remove them.
   - Next: profile the relay inside and outside a burst in the same run. A CPU sampler on `darner-relay`, or a WPR CPU trace, split by time window.
   - The handoff already has that profile (`relay-prof-1`, sampled in the phase). The relay was 97 % busy, and 39 % of that was `descriptor::release_dynamic_batch`: a lock per slot for what it keeps, plus a shard lock and a push per retired resource.
   - **Code done, not run yet:**
     - `host::retire_resources` retires a batch with one look at the counts and one shard lock. It's always on and changes no behaviour.
     - `DARNER_RELEASE_ASIDE=1` (off) hands a landed flight's dynamic slots to a `darner-release` thread. A recording that finds no free slot gives back what's waiting first, so no table is lost to slots that are only queued.
     - Next: ReBAR runs with it on and off, counting the runs that enter the long phase (it was about half of them).
   - **Runs `aside-1-*`** (RTX 5080, 3 on and 3 off, with `CARD_STEPS_IN_PLACE`, `POOL_FORWARD`, `REBAR_COPY_WAIT`, `REBAR_BACK_SKIP`): none entered the long phase (at most 7 frames over 100 ms a run), so the bursts are not decided.
     - Relay landing median on 5.5 / 16.9 / 7.7 ms against off 11.2 / 17.8 / 12.8.
     - Mean frame on 25.6 / 29.8 / 25.2 against off 26.9 / 29.2 / 33.5 ms: inside the run-to-run spread.
2. **About 350 pool fills a frame still go through `read_via_card`** (about 3 ms of round trips).
   - Card steps refuse them because a dragged title copy's *source* is an in-place shadow (`holder()` rejects `shadow.in_place()`).
   - Fix: let card steps use the placed buffer as the source for in-place shadows backed by card memory (heap twin, ReBAR pool). Check that the heap twin's sync runs before card steps' list.
   - **Code done, not run yet: `DARNER_CARD_STEPS_IN_PLACE=1`** (`card_steps.rs`, `in_place_sources`).
     - Twin sources are read through the placed buffer, with the all-resources UAV barrier first; the buffer is held until the list has run.
     - Pool sources are read through the pool's whole buffer (`Src::Pool`), for a title copy whatever its destination.
     - The sync check holds: both send paths call `heap_twin::sync` before `ExecuteCommandLists`, our list included, and steps of ours that write the twin force that sync.
     - Destinations in place stay refused. So do sources over title memory in place.
     - Each refusal of a copy in place now names its backing on the card steps line. The first run shows how many of the 350 were the twin. If most were "title memory in place", this switch doesn't reach them.
     - Next: one run with the switch on and off. Compare `read_via_card` round trips and the pool fills taken. Then a picture check.
     - The `IN_PLACE` runs showed 1.24 submissions a frame waiting because a later submission refreshes another host copy over a pool copy's bytes (`REFRESHED`; settle about 7.5 ms a frame). `DARNER_CARD_FORWARD` can't help: it forwards only from the writer's host copy, and a pool copy has none.
     - **`DARNER_POOL_FORWARD=1`** (off). Runs `pool-fwd-*`: all of those refreshes were of copies *in place in the pool itself*, whose refresh reads nothing on the CPU (`update_ranges`, `refresh_as`) and whose lists read the pool on the card behind the copy's flight (its card-steps list ends with `pool_done`). So the switch lets such a refresh pass on every path (`copied_reads`, also `copied_read` for `late_blocked` and the relay wait): about 5 a frame. For another host copy, not carded and not in place, it forwards from the pool's own buffer (`Src::Pool`) in the list ahead of the submission (none seen in the runs). The card steps lines count both, and why a refresh is still refused.
     - Result (`pool-fwd-3`, one run, against `pool-fwd-1-Enabled-*`): settles 1.35 → 0.28 a frame, settle 10 → 2 ms; pool round trips about 1 a frame. Frames unchanged (median 28.2, mean 30.2 against 27.6–28.5 and 29–30): the card limits these frames (lists 19 ms, idle 7.7). Pictures differ from a base run less than two base runs do.
3. **A texture read-back retiled by the card can't be skipped** if its ticket is invalidated before the flight runs. Watch for a reused pool texture showing an old result.
   - **Fixed (`DARNER_REBAR_BACK_SKIP`, on; `=0` restores the old behaviour).**
     - The retile runs under a predicate in upload memory. It takes a slot from the ring the upload guard uses (`texture::predicate_slot`).
     - Invalidating the ticket sets every live slot of it to skip, so a list that hasn't reached the retile leaves the memory alone.
     - `texback`'s ignored card test checks it: it records, invalidates, runs, and the pool keeps its bytes. It fails with the switch at 0.
     - Counted as "called off before they ran" on the read-backs line. That slightly over-counts, because a ticket invalidated after its list ran but before landing is counted too.
4. **Ordering gap.** A later submission's pool fill not taken by card steps reads through `read_via_card`, which doesn't wait for an earlier card copy into the pool still in flight. Track pool destinations in flight, or take all pool fills on the card (point 2).
   - **Code done, not run yet** (no switch: it only acts on copies into pools, which exist only with `DARNER_REBAR_POOLS=1`).
     - The destinations in flight were already tracked (`Taken::pool_copied`, writers with no host copy in `card_steps::copies`). Nothing looked at them for fills, buffer copies or textures.
     - `card_steps::pool_copy_read` finds a step left to the CPU that reads or writes those bytes. That covers a fill (`read_via_card`, on its own queue), a buffer copy reading or writing there, and a texture's upload.
     - The submission then waits for those flights to land, like any other read of what flights write:
       - with no card steps, through `late_blocked`;
       - with card steps, for the steps they did not take;
       - `beside` stands aside.
     - Counted as "submissions that waited for one not landed" on the pool copies line. A run should show it near 0. If it isn't, take those fills on the card instead.

## Roadmap (adjusted 2026-12-06, night)

This section is the plan. The sections below it are kept as they were written.

### Goal

Unchanged: the lowest frame time, the card at its power limit, as little CPU overhead as possible, on machines from 2 cores to many. Two things were added by the user on this date: the streamed data that stays in PC memory is a priority, and the console's instruction set is to be handled properly instead of by faults.

### Roadmap as of 2026-12-07, 03:30 (supersedes the order lists below; the sections below keep the reasons)

**Where the frame stands** (route at native 2560x1440, quiet machine, medians): frame 23.4-27.2 ms across passes (22.1-24.2 with eight recording threads), 150-290 frames over 40 ms in a three-minute pass, the card's lists 21-25 ms a frame at 185-202 W and 99 % busy, list translation 105-140 ms of processor time a frame. The target is 16.67 ms with the card near 360 W. The card sets the frame.

**Settled by measurement tonight (do not reopen without new data)**
- Late textures: the "stuck slots" and the minute-long waits are counting artifacts or 1x1 textures nobody draws; the "out of time or bytes" figures are overstated by a sticky mark; the pass serves a due slot within about a frame. Memory pressure in our runs came from the editor's language server. `DARNER_STAND_LANDED`, `DARNER_FLIP_REQUEUE`, `DARNER_TEXTURE_CATCHUP_PRESSURED`: no gain. `DARNER_TEXSPK_PASS_MS=auto` works.
- CPU per draw: no existing switch gains. The game's transient view pool turns over 94-96 of 216 pages a frame (no one-to-one host heap), and a table is bound 1.05 times per fill (nothing to gain from writing it once). 84 % of table entries are buffer views; of those 71 % are the game's own buffer objects, 17 % streamed pieces, 12 % loose windows.
- Card: `DARNER_CLOSE_LEAN=2`, `DARNER_INDIRECT_BATCH=3`, `DARNER_UAV_FOLD`, `DARNER_GROUP_WAITS=ended` (breaks the picture), `DARNER_TEXBACK_LAST`, `DARNER_TWIN_READ_UAV`: nothing. `DARNER_TWIN_TEST_ONLY`: one copy of 14.
- Memory: pipelines made ahead and let go are now really freed (6,925 in a run). `DARNER_TEX_DISCARD` frees nothing and is not worth repairing. `DARNER_STREAM_WINDOWS=fill` is correct but costs frame time while nothing binds from it.
- Placement: `DARNER_PROCESS_CORES=reserve` crashed in the driver's pipeline compile twice: not usable. Eight recording threads (`DARNER_RECORDING_THREADS=8`): about 2.5 ms better on the mean in three pairs.
- Sources read: Ocean Drive is CNF-Larp's engine; Gimzzy-Larp 3.0.0 is a re-cut, not a successor of 2.0.0; CNF-Larp's replacement shaders restate the game's programs and cannot be shipped; our translator's own lift (`emit/rayquery.rs`) is the form to keep.

**Order of work**
1. Slow frames (most of the frames over 40 ms): one clock per frame for the texture pass and no doubled or tripled cap under `auto` (`DARNER_TEXSPK_SHARED_CLOCK`, `DARNER_TEXSPK_AUTO_FLAT`; 206 of 254 slow frames carry 15 ms or more of pass); decoration-bake settles (`DARNER_BAKE_FLUSH_NARROW`; 364 settles a pass, up to 12 in a frame); then the existing `DARNER_SETTLE_UNLOCKED` and `DARNER_SWEEP_AHEAD` in one pass. Both fixes are built and compiling.
2. Eight recording threads as the default once the user has driven with it.
3. CPU per draw: `DARNER_TABLE_BUFFERS`: buffer entries resolved by the shader from card-side rows (rows built; the game's own buffer objects that live in card memory being added; the shader part being built; then the bind part). Estimate 12,000-15,000 of 50,000 instructions a draw. Then runs of draws as one indirect call.
4. The card: a capture with markers (markers exist; the capture is not taken) to see what precedes each idle stretch; then the waits that the known bindings of item 3 allow to be dropped; a compute queue of its own last (high risk).
5. Ray tracing (track R): the one translator batch (page-crossing fix, a refusal reason per loop, the pass cap, later the table-buffers shader part and exact mesh counts) compiled offline once; then three route passes (off, the game's builder, `DARNER_HW_RT=1`) with `DARNER_HW_RT_CENSUS=1`; then hit positions, a fallback for refused loops, compaction, and a check mode that runs walk and query side by side.
6. Memory: the stream windows' bind slice, textures from the window, PC copies of final chunks dropped (estimate 2-3 GB); a like-for-like reading of the old and the current exe at a standstill (the working set grows when the PC has room: compare the same column).
7. Stability and stutter: the record-set guard is in (from Gimzzy-Larp 3.0.0); buffers of more sizes made ahead and one maker per pool (estimate 10-25 % of frames over 40 ms); the pipeline made at first draw (one frame of 937 ms).
8. Archives (tool side): the reader works with the key found in the user's own executable; next, what the graphics-heavy resource kinds are (one kind holds 118 GB of graphics with 200-byte descriptions), then the detiling converter and decode on the card.
9. Cleanup when the above is in: remove `DARNER_STAND_LANDED`, `DARNER_FLIP_REQUEUE`, `DARNER_TWIN_READ_UAV`, `DARNER_TEXBACK_LAST`, `DARNER_TEXTURE_CATCHUP_PRESSURED`, `DARNER_TRANSIENT_PAGES`, the parked `DARNER_TABLE_LISTS`.

**Rules learned for measuring**
- A pass whose frame times are read runs with the agents' compilers held (builds beside a pass tripled its slow frames) and with the editor's language server off.
- A change in `crates/darner-shader/src` rekeys every shader: collect such changes and compile offline once (`darner preload --all` with the same switches) before any run.
- In-run switching (`DARNER_AB`) resolves 0.1 ms of card time; frame and CPU figures still need a quiet machine.

### Update of 2026-12-07: what the measurements since changed, and the order now

**Late textures: the cause is in our own bookkeeping, not in decoding or uploading.** On the route at native 1440p the textures that become ready wait 15 ms at the median (with the texture pass at 16 ms a frame; 29 ms at 8). The lateness is 800-1,150 slots that wait more than 10 s, the oldest for the whole run, all with one signature: the game writes a placed view into the slot before the texture's bytes are streamed, the slot is put off ("later"), the bytes arrive afterwards, and the pass over textures picked by index never sees the slot again ("never seen" for 1,140 of 1,146). The draws that "read a stand-in" through tables are all the game's own null views and targets: no lateness there. A study of why such slots are never revisited is under way; the fix (a landed stream write over a waiting slot's memory makes it due) is the first item below. Decoding on the card would not change this.

**The texture pass budget:** 16 ms a frame instead of 8 halves the waits that end and costs no frame at 1440p; 32 gains nothing and costs frames. To do: an adaptive cap (more where the card sets the frame).

**List translation: no existing switch is a time gain; the host-heap idea is dead.** Counters by region of the game's view heap (2 list threads, per frame): tables made anew for chunks 9 and above 7,399 with 45,868 entries, of which 44,746 come from the list's own view cache and only 725 are made; on the direct path the three ring chunks inside the copy (6-8) take the slow branch for 7,395 of 10,388 entries every frame (a driver create each), chunk 5 mostly answers "known in the list" (54,404). So making tables anew is already the cheaper path per entry; mirroring more in place would cost more. Measured in instructions per draw against a base of 52,700: the list-view trio 49,400 with the same cycles (no time gained), the heap memo 51,600, null keep and stride skip nothing, the boundary shifts nothing; sharing tables across lists slows the frame from 35 to 51-58 ms as built. What does cut list time is placement: whole cores for the list threads take a quarter off their processor time.

**The game's own threads.** Its eight workers are the threads that ask for console processors 0-7 (confirmed by the thread log: 55 threads, masks none 35, 0-13 15, 8-12 11, 0-7 8, 8-13 3, 13 1). Each on an efficiency core of its own (`DARNER_TITLE_CORES=workers`): 88.5 ms of processor time a frame against 94.9, instructions per cycle unchanged at 0.34, frame unchanged: a small gain, and it shows that the low instruction throughput is not caused by being moved between cores. The `umwait` wait pair is live; its effect is not measured yet.

**The card (plan by a Fable agent at high effort).** The global bracket around placed copies fires about once a frame: not a lever. The waits are inside the game's lists: about 800 of its barriers a frame each become a global wait, 200-290 clamp passes of ours precede indirect dispatches, every list ends with bookkeeping copies, and 333 texture copies a frame have no known owner; together about a third of the card's floor, the rest is shader latency. Narrowing barriers never measured a gain; leaving waits out did. Single-run comparisons of the existing switches are inside the noise (16.1-17.3 ms of card time against 16.7); `DARNER_GROUP_WAITS` turned out to do nothing with our list threads (the replayed call passes no groups), which is itself an item.

**Tooling.** One run can now flip switches in phases and report on against off with the spread between cycles (`DARNER_AB`, the `ab` build feature, `sampler/absum.pl`); counters per thread (`pmc-run`, `pmcrow.pl`); the late-texture lines (`DARNER_STREAM_STAGES`, `standsum.pl`); capture markers (`DARNER_MARKS=1`); the game's thread log (`DARNER_TITLE_THREADS_LOG=1`). Standstill runs are 40-60 s of world instead of 75.

**Merged since the table above was written:** the console instructions replaced before the game runs, only where the CPU lacks them, the wait pair as `umwait` where the CPU has it; thread pool sizes from the kinds of cores; the index of reads in flight; libdeflate as the zlib decoder (21 % less decode time); the driver-cache trim as default; the allocator's second slice; the masked wait, the view-finish guard and the audio lock fix; three small per-draw switches (off); capture markers; the stuck-slot lines; the thread log and the worker placement (off). Done and waiting to be merged alone: the shader fix for accesses that cross a 64 KiB page (every shader retranslates once).

**Order now**
1. Late textures: the fix for slots never revisited, then the adaptive texture pass budget; verify on the route (stuck slots over 10 s toward zero).
2. The daily exe built with the `ab` feature (after one run shows it costs nothing unused); then every comparison below is one run.
3. The card, in the plan's order: bookkeeping out of the lists; a capture with markers to see what precedes each idle; fewer clamp passes; the game's waits passed with their groups (the `DARNER_GROUP_WAITS` replay), then lazy waits; texture copies by cause.
4. Placement as one policy on the route: whole cores for 4-6 list threads, a core for the submitting thread, the workers on their own efficiency cores; `umwait` against `pause` measured.
5. Memory: the streamed-data arena tried in a run (its index is in), the discard switch repaired, staging accounting, the trim seen acting in a warm drive.
6. The shader page-crossing fix merged alone, with its warm-up and a before-and-after of the card's time.
7. Every known pipeline made ahead of the user's next drive (`darner preload --all`).
8. The submitting thread's three largest parts profiled.
Behind these, in the user's order: the `.rpf` reader with the game as the key, textures stored detiled by the converter, decoding on the card.

### Update of 2026-12-07, later: toward bare metal on the graphics side

**What the console gives the game for free, and what stands in for it here.** One memory for CPU and card; bindings that are addresses written with plain memory writes; 64-lane waves. ReBAR gives the first only one way: the CPU writes card memory at 10.7 GB/s but reads it at 0.015-0.1 GB/s (about 1 µs a read), and one heap has one CPU mapping of at most 3 GiB. So what the game's CPU writes and the card reads can live in card memory (done for the write-combined pool, the alias pool, pieces, uploads); what the game's CPU reads keeps a side in PC memory.

**The keystone: write-once stream windows** (item 4 of "Revised plan for the copies and the card" below; the surviving part of `docs/1c-page-tiles.md`, with its 4 GiB windows overlapping by 2 GiB). A streamed chunk's card memory sits at its own offset in reserved windows over the card-facing window. Then a view over streamed memory is an offset; shaders reach bytes in one step; runs of draws can go out as one indirect call of several records (0.18 µs a record measured against 0.8-2.7 µs a call); and the game's waits can be judged, because bindings are known. Recommended place in the order: directly after the late-texture fix and the twin copies.

**The view heap limit** (the game's 1,245,184 slots against the card's 1,000,000 views): a planning agent is on a design that makes a table bind an offset (the game's own heap made smaller by a patch at load, a fixed remap by chunk shared with the shaders, or buffer entries resolved by shaders so that only textures need host views).

**Track R: ray tracing near bare metal (added on the user's word, 2026-12-07).** Today the game's ray tracing runs as its own console programs, translated: they walk the console's acceleration structures in compute shaders. Present in the tree and off: `DARNER_HW_RT=1` (`darner-gpu/src/hwrt.rs`: native bottom- and top-level structures built on the card from what the game gives its builder library, the game's trace programs lifted to host ray queries; ported from the VIctory hardware-RT forks). CNF-Larp has its own form, reported working for the most part and not tested here: `larp-gpu/src/rt.rs`, `bvh.rs`, `larp-shader/src/emit/rayquery.rs`, and most of its 85 replacement shaders (`shaders/replace/`) are ray-tracing programs with the console's walks written as host ray queries. Steps: (1) what the game traces in Series X mode and what it costs on the card now (programs by hash and time from the card meter and a capture with markers); (2) a read of both implementations side by side: what each builds, what it replaces, what is missing (a study agent); (3) `DARNER_HW_RT=1` in one run on against off: picture, card time, memory, stability over a route; (4) the better form, or a merge of both, as the default where the card has DXR 1.1, with the translated walk as the fallback.

**Card copies by cause (counts run `cw-counts`, plan by a Fable agent).** 114 texture copies a frame, 17.2 megatexels: 14 between depth textures and their colour twins (12.4 megatexels: one 2560x1440, ten shadow-map arrays, three through a buffer), 23 read-backs, 11 of the game's own, 57 small uploads. A twin exists for a depth texture that shaders also write through unordered access. Redundant today: a bind that only tests depth counts as a write; a shader that only reads through such a view counts as a write; every list copies its twins back at its end, read or not. Each copy brings four state changes. Building: a trace by trigger (`DARNER_TWIN_TRACE=1`), and two rules, off (`DARNER_TWIN_TEST_ONLY`, `DARNER_TWIN_READ_UAV`). Later, by the trace: reads served from the twin, the list-end copy left to the next use, read-backs only of a texture's last write in a submission.

**The game's waits (counts run).** Of 893 a frame: 31 provably redundant, 154 needed, 76 back-to-back repeats, 630 unknown (bindings by address, picked by index or placed; draws, copies and list ends between). `DARNER_GROUP_WAITS` now works with our list threads (it did nothing before: the replay dropped the groups); its setting `ended` breaks the picture (white, the exposure reading unfinished results) and is not faster; `named` is to be tried. In one run (`ab-card-1`, card ms on against off): `DARNER_CLOSE_LEAN=2` -0.01, `DARNER_INDIRECT_BATCH=3` -0.12, `DARNER_UAV_FOLD` +0.17: none is a gain. Lazy waits need the bindings resolved first (the stream windows).

**Shaders made ahead.** A switch that changes translation (`DARNER_SAMPLED_MARKS=1`, the page-crossing fix) retranslates every shader: run `darner preload <game> --all` with the same switches and cache before such a run instead of letting a game run compile (the route pass `mv-sf-off` lost its route to that).

### What limits performance, in order (the card left out, on the user's word)

Ranked by the time each bounds a frame by, from the measurements in the table below. The card is left out of this ranking (track G stays paused): at native 1440p it is still what the frame waits for, so each item below is what comes next once it is not.

| Rank | What | How much, per frame | What is planned against it |
|---|---|---|---|
| 1 | List translation | 121-151 ms summed over 8 threads = 15-19 ms of wall time; already level with the card at 853x480 (frame 19.4 ms, card 16.2) | C1 (the host heap that mirrors what the game uses: a quarter to a third of it, estimated), P1-P4 (whole cores and counts from the machine: a quarter of its processor time, measured), C2, C3 |
| 2 | The game's own threads | Each of its eight workers needs 11-14 ms of processor time a frame at any frame rate: a floor of about 13-14 ms | P3 (each worker on a core of its own instead of being moved at every wake), I3 (a real wait for `mwaitx`: a game thread spins on a core while the card is busy), I1-I2 (no more instruction faults), P5 (the game's waits served in user mode) |
| 3 | The submitting thread | 10-11 ms (18 when the work began) | S2 (creations under locks every submission takes), then its three largest parts: the lists' steps 2.5-3.2, copies in the card's memory 2.6, planning 1.3-1.6 |
| 4 | Memory running out (smoothness, not the median) | Working set 17-20 GB in motion at the user's settings, the PC out of RAM: paging stutter, and texture prefetch throttled by the layer itself (late textures) | M1-M5, the streamed data first (4.8-5.2 GB of it resident, 2 GB more for the game's view of it) |
| 5 | Compiles in play (smoothness) | Frames of 130-450 ms in areas not visited before | S1 (every known pipeline made ahead) |

Ranks 4 and 5 do not move the median frame; they are what the user sees as stutter and late textures, and the streamed data in memory was named a priority by the user.

### Where a frame goes now (medians per frame)

| | Standstill, 853x480 internal | Standstill, 6 reserved cores | Route, native 1440p | The user's drive, native 1440p |
|---|---|---|---|---|
| Frame | 19.4 ms | 20.6 ms | 27.7 ms | 30.6 ms |
| Card, the game's lists | 16.2 ms | 15.9 ms | 24.9 ms | 27.6 ms |
| Card with nothing of ours queued | 1.7 ms | 2.6 ms | 1.1 ms | 1.0 ms |
| Submitting thread, in its submissions | 10.8 ms | 12.8 ms | 10.5 ms | 10.1 ms |
| of it: the lists' steps (refreshes, copies, fills) | 2.6 | 2.8 | 2.5 | 3.2 |
| of it: copies in the card's memory | 2.6 | 4.5 | 2.6 | 2.6 |
| of it: planning the steps done on the card | 1.6 | 1.6 | 1.5 | 1.3 |
| of it: waiting for the submission lock | 1.7 | 1.1 | 1.1 | 0.3 |
| of it: asking the write watch | 0.6 | 0.6 | 0.6 | 0.6 |
| of it: the heaps' records | 0.8 | 0.7 | 1.4 | 1.4 |
| Sending thread | 2.7 ms | 2.8 ms | 3.1 ms | 3.1 ms |
| List translation, summed over its threads | 121 ms | 95 ms | 139 ms | 151 ms |
| Draws | 7,675 | 7,735 | 7,819 | 11,117 |
| List translation per draw, on a processor | 14.7 us | 11.2 us | 16.4 us | 12.9 us |

Runs: `pmc-f8`, `pmc-r6`, `mv-ram-1440-nc`, the user's drive of 2026-12-06 evening. The submitting thread was 18 ms a frame when this work began. At native 1440p the card sets the frame; the submitting thread is two fifths of it.

### What the night's measurements changed

- **The rising cost per draw is the machine, not the software.** Hardware counters per thread (`sampler/pmc-run.ps1`, `pmcrow.pl`): about 50,000 instructions per draw at 2 and at 8 list threads alike, 8.6 us a draw at 2 threads and 13.8 at 8, because the process asks for about 18 processors' worth of time on 8 performance cores: the list threads end up on efficiency cores a third of the time and share cores the rest.
- **Every earlier A/B of per-draw cost was made at 8 freely placed threads, where identical runs differ by 1.5 us.** From now on: instructions and cycles per draw from `pmc-run`, at 2 threads or under `reserve`.
- **57 % of a list thread's time is descriptor tables, about 40 % of it tables made anew each frame**, and only because NVIDIA caps a view heap at 1,000,000 while the game's per-frame tables sit in thirteen chunks past our copy of its heap.
- **RAM in motion at the user's settings: working set 17-20 GB**, the PC out of memory. The largest piece is streamed data kept in PC memory (4.8-5.2 GB resident of a 6.2 GB section); then the game's view of streamed pages 1.9, the driver's shader cache file 2.0, our heap 2.0, the driver 1.4. About 10.7 GB of the commit is card memory shown to the process, not RAM.
- **The console's instructions:** `insertq` faults on every execution (about 3,300 a second at standstill); `mwaitx` is replaced by `pause`, which turns the game's wait on a fence value into a `pause` + `Sleep(0)` loop (one game thread: 19 % of its time at standstill).
- **The game's eight worker threads** wake about 6,000 times a second each for jobs of about 100 us, and are moved between cores at each wake (0.32-0.38 instructions per cycle, 92-105 ms of processor time a frame).
- **Gimzzy-Larp 2.0.0 and DelusionFix 1.3.4 were read in full** (`gimzzy-2.0.0-ro`, `delusionfix-ro`): nothing in them lowers card time by default on NVIDIA or cuts instructions per draw by more than a percent; what they have that we lack is listed under the tracks below.

### Track M: memory, the streamed data first

- **M1, measured switches we already have** (route at 1440p with `DARNER_RAM_CENSUS=1`): `DARNER_RAM_TRIM=soft` working set 17.3 -> 13.2 GB, same frame median, tail to be repeated; `DARNER_TEX_DISCARD=1` (texture pages given back once the card holds them) is BROKEN on the current defaults: the run `mv-ram-disc` never left the loading screen (11 draws a frame for ten minutes) and its own counters show nothing given up (`no_hash` for nearly every texture): to be repaired, or replaced by M2 and M3; the driver-cache part of the trim to become the default (about 2 GB, clean file pages).
- **M2, streamed data as an arena** (`DARNER_STREAM_ARENA=1`, Larp's design, ported, off): needs an index of reads in flight by destination first (Gimzzy's `dstorage/destinations.rs`, 112 lines): a queued read into a released block is unguarded today. Then measure it with M1's discard. This is where the 6.7 GB is.
- **M3, streamed pages whose bytes live on the card given up for good** (the earlier D2): the touch audit found 64-66 % of streamed texture bytes never touched by the game's CPU.
- **M4, staging:** DirectStorage staging charged for file reads and intermediates too, with the game's 32 MiB limit (try `DARNER_DSTORAGE_STAGING_MB=32`, `DARNER_DSTORAGE_BUFFER_BUDGET=64`, watch streaming speed).
- **M5, name the 64 MiB write-combined regions** (10.7 GB of commit): which heaps or resources they belong to (`DARNER_MEM_OWNERS=1`), and whether Larp's write-combined heap committed as used applies.

### Track I: the console's instruction set

- **I1 (being built, `wt/insn`):** known places replaced before any thread of the game runs (`insertq` by SSE2 code, `clzero` loops by stores, `clwb` by no-ops, the waits as today), and every place that still faults logged once with its address and bytes.
- **I2:** fly the route and a drive with I1, complete the table from the log.
- **I3:** a real wait for the `mwaitx` routine: `umonitor`/`umwait` where the CPU has them (I1 logs whether it does), the original instructions on AMD hosts, `pause` elsewhere.
- **I4:** confirm that routine is the game's fence wait (the fence value reads rise from 4 to 6,800 a frame when the card is the limit), and what its timeout is.

### Track P: thread counts and placement by machine

- **P1 (done, off by default):** `DARNER_PROCESS_CORES=reserve`: whole performance cores for the list threads. 8 free threads 13.8 us a draw, 6 on reserved cores 10.6, 4 on reserved cores 9.6; with 6 reserved the rest of the process is squeezed (submitting thread elapsed 8.7 -> 11.2 ms, 8 frames over 40 ms against 1).
- **P2:** counts from the performance cores inside the affinity mask for list, wide, landing and recording threads (today: total processors; a 2P+8E laptop gets 6 list threads). Gimzzy's `cpus.rs` is the shape; the constants come from P1's runs.
- **Out of scope (the user, 2026-12-06):** machines with 2 or 4 cores and no efficiency cores get the merged thread-count rule and nothing further from us; improvements for them are left to others, through pull requests.
- **P3:** the whole policy on a hybrid machine: the submitting thread and the game's main and recording threads on performance cores, the list threads on whole performance cores, each of the game's workers on an efficiency core of its own (no moving), everything else free. Overrides for each.
- **P4:** tune P1-P3 on the route (a scene the CPU limits): needs the bench exe at current `rebar`.
- **P5 (larger, not designed):** the game's events and semaphores served by the layer with a short wait in user mode before the kernel wait, so that jobs 170 us apart do not each cost a sleep and a wake.

### Track C: CPU per draw

- **C1, a host heap that mirrors what the game uses** instead of its first 606,783 slots, so that the per-frame tables take the direct path. First a census by page of which slots bound tables and index picks touch (how sparse the thirteen frame chunks are, whether they are rings), then the design. Expected from the profile shares, not measured: a quarter to a third off the per-draw cost on NVIDIA.
- **C2, lines several threads write:** even on whole cores the instructions per cycle fall with the thread count (1.21 at 2 threads, 0.98 at 6). `HostHeap::keep_ref`, `Mutex::lock` and reference counts are 1.8 of 8.6 us a draw. `DARNER_SLOT_REFS_ONCE` (removed; -2 % at 2 threads) to be judged again at 6 threads under `reserve` from a build with its removal reverted.
- **C3, small:** unchanged writes to the write-combined stride table skipped, null views not rewritten, the heap lookup remembered per list (each judged by instructions per draw).

### Track G: the card (paused by the user on 2026-12-06; two small items only)

- **G1:** count the copy barriers (`DARNER_BARRIER_STATS=1`), then A/B `DARNER_NARROW_BARRIERS=place` and extend it to constants snapshots: today each buffer copy makes the card finish all earlier work. The only card-side lever found in either project read tonight.
- **G2:** a UAV fence only where a barrier is reached by a memory access (about 60 lines in the translator).

### Track S: stutter and stability

- **Done:** the range-allocator fix (on by default); the bound on our seqlock reader's spin.
- **S1:** `darner preload <game> --all` with the play's switches and cache before a drive, so that nothing compiles in play (today only pipelines already used are warmed once a used list exists).
- **S2:** the streaming piece allocator's locks (DelusionFix, larp PR #615): buffer and 64 MiB heap creation happen under locks that every submission takes; a slow creation when RAM is short stalls the submitting thread. About 400 lines.
- **S3:** the masked 32-bit GPU wait (our reader ignores the mask), after a look for "not met at a present" in logs.
- **S4:** the guard against an endless view-finish job; the audio lock leak without an output device.
- **S5:** shader accesses to the game's memory that cross a 64 KiB page (a translator fix of about 100 lines: all shaders retranslate once).
- **S6:** the one driver abort at load under `reserve` with 8 threads (`dumpwho.exe` reads the dump): watch for a repeat.

### Later, behind the card track: decoding on the card, textures stored for the PC (the user's design, 2026-12-06 night)

The converter would store each texture of a texture pack detiled, in the PC's layout, per mip, GDeflate-compressed, with the texture's description in the index; at run time the card decodes straight into the final host texture. Against the earlier design this needs no landing buffer and no detiling at run time, and bytes the game's CPU never reads need not exist in PC memory at all.

What it takes, and what bounds it:
- The converter knows 16 KiB chunks today (the pack's `RDS5` table), not textures: it has to read the pack's texture directory (`ETPF`) for format, size and mips; the detiling code is in `darner-formats` (`texture.rs`, `detile_params`, `detile`) and can run in the tool, checked by tiling back and comparing, as every range is checked now.
- The game asks for console-layout chunks into its own memory: such a request may complete without writing bytes only for textures its CPU never reads (the touch audit: 64-66 % of streamed texture bytes); the rest keep today's path. The host texture is made at request time from the index and claimed when the game places its texture over those pages.
- Texture packs are a small share of what is streamed: the counting run had 294 MB of requests hit them against 7.4 GB from the other archives, and on the route BCPack output is 37-59 MB per 5 s against 1.1-1.7 GB of zlib. The other archives (`.rpf`) need their own reader before this path can cover them.
- First, with track M: a census of what the stream pool holds by kind (texture, buffer, other) and by archive type, to know what share this can remove.

### Fixes learned, with their state (so that none is forgotten)

From our own measurements (ours), Gimzzy-Larp 2.0.0 (GZ) and DelusionFix 1.3.4 (DF). "Merged" means on `rebar`, local.

| Fix | From | State | Track |
|---|---|---|---|
| The game's range allocator: `slot_ensure` under its own lock, the -1 link rejected (a freeze or a wild write between the game's workers) | DF, GZ | Merged, on by default | S |
| Console instructions replaced before the game runs (`insertq`, `clzero` loops, the waits); places that still fault logged | ours | Merged; 16 places in the table; the route and a drive still to be flown for the rest | I |
| A real wait for the game's `mwaitx` routine (`umwait`; this CPU has it) | ours | To do | I |
| Our seqlock reader's spin bounded | DF (idea) | Merged | S |
| Buffer and heap creation outside the piece allocator's locks; `take()` without the lock when idle | DF | Merged (slice 1); slice 2 to do: free runs by size class, the fast reject of dead objects, chunk pieces dropped outside the lock | S |
| The driver's shader cache views handed back (about 2 GB) | GZ, DF | Merged, the default; acts only when RAM is short; `DARNER_KEEP_RAM_GB` set beside it by `play.rs` to be looked at | M |
| An index of reads in flight by destination (the arena needs it; a queued read into a released block is unguarded) | GZ | To do | M |
| Streamed data as an arena, texture pages given back once the card has them | Larp's base | Ported and off; the discard switch hangs at loading: to repair | M |
| DirectStorage staging charged for file reads and intermediates, the game's 32 MiB limit | GZ | To do (first try the two existing settings) | M |
| Thread counts from the performance cores inside the affinity mask (list, wide, landing, recording) | GZ (shape) | To do; also one A/B of `DARNER_WIDE_THREADS=4` | P |
| Whole performance cores for the list threads | ours | Merged, off by default, measured | P |
| Shader accesses to the game's memory that cross a 64 KiB page | GZ | To do (translator: all shaders retranslate once) | S |
| The masked 32-bit GPU wait (our reader ignores the mask) | GZ | To do, after a look for "not met at a present" in logs | S |
| The guard against an endless view-finish job; the audio lock leak without an output device | GZ | To do | S |
| Every known pipeline made ahead of play (`darner preload <game> --all`) | GZ, DF (their default) | To run before the next drive; then decide the default | S |
| Six one-time LUT shader hashes waited for like scene inputs | GZ | To do | S |
| Buffer copies bracketed by buffer-scoped barriers instead of global ones | DF | Counter and a narrow form exist, off; with the card track | G |
| A UAV fence only where a barrier is reached by a memory access | GZ | To do; with the card track | G |
| Unchanged writes to the write-combined stride table skipped; null views not rewritten; the heap lookup remembered per list | GZ, DF | To do, each judged by instructions per draw | C |

Read and not for us: the low-VRAM mode and sharing threshold (cards under 12 GB), the pipeline drop grace (unreachable on this game build), the audio buffer pools (the system heap only), the indirect split (we run those whole), the AMD-only shader levers, the descriptor-table copies freed after 16 resets (a structure we do not have), denormal flushing (the game sets flush-to-zero itself; `wt/denorm` kept unmerged).

### Order of work

1. **List translation:** the census by page for C1 and then its design (the largest single lever); P2 (counts from the performance cores) and P3 (the whole placement policy) tuned on the route (P4).
2. **The game's own threads:** I2 done for the standstill scene (16 places in the table; fly the route and a drive for the rest), then I3 (`umwait`: this CPU has it) with I4; P3's part for the game's workers.
3. **The submitting thread:** S2 (in progress), then a profile of its three largest parts.
4. **Memory:** the driver-cache trim is the default now; M2 (the index of reads in flight, then the arena) and M3; `DARNER_RAM_TRIM=soft` repeated for its tail.
5. **Compiles in play:** S1 before the next drive.
6. S3-S6 as agents are free. The card (G1, G2) when the user resumes that track. GDeflate decoding on the card stays behind these: the stage timers showed that neither decoding nor uploading is late on the route.

Progress on 2026-12-06 night: I1 built and measured (five seeded places replaced at load, the range-allocator fix placed, the game runs; the emulation counter reached 65,536 at 72 s into the world against 24 s before; eleven more places taken from the run's log into the table); this CPU reports `waitpkg` yes, `monitorx` no; the driver-cache trim is the default mode of `DARNER_RAM_TRIM`.

## Roadmap (adjusted 2026-12-06)

This sets the order of work. The roadmap of 2026-12-05 further down is kept for what it says about the switches built from it.

### Goal
- **Darner's own cost as small as possible, on the CPU and on the card.** The frame rate should end at the game's own threads, and the card should run at its power limit (about 360 W on an RTX 5080).
- 16.67 ms is the first mark, not the end.

### What the measurements changed
- **Where the per-frame copies come from** (standstill, per frame; `DARNER_PAGE_NOTES=check`, `DARNER_STREAM_PAGER=count`):
  - **The alias pool** (render targets and pass-lifetime buffers; addresses over few physical pages): about 5 MB of card writes are landed into game memory and uploaded again through other addresses of the same pages. Nearly all landings are in this pool.
  - **The streamed windows:** about 6.5 MB of buffer copies. 78 % of those bytes did not change (66 % were marked by a guard fault elsewhere in the same 64 KiB page, 12 % by nothing); 7.5 % changed.
  - **The game's pager** is quiet: about 57 MB a second placed and freed.
- **So the copies need neither a tile-mapped page store nor a replaced pager.** Two rules of CNF-Larp's remove them: the alias pool is owned by the card, and a streamed chunk is final from its placement to its release.
- **The first slices of Larp's descriptor model are slower than the base** (`DARNER_TABLE_LISTS` frame +4 ms, `DARNER_TABLE_STAGING` +10 ms). Lists are still made per draw, every view through a table costs a compare and a load in the shader, and staged views are dropped 2.8 times a frame by global counters. Larp drops one record at the event that changes it. Both stay off; track C does it in full.
- **The card's time is overhead too, not rendering.** Its lists take 17–19 ms at 853x480 at about 110 W, and about 20 ms at a ninth of the pixels against 27 ms native. That time is latency: drains, small dispatches run alone, slow lookups. The card reaches its power limit only when this floor falls. Resolution and ray tracing then turn the frame into pixel work.

### Where a frame goes now (standstill, 853x480 internal, all defaults, means)
| | per frame |
|---|---:|
| frame | 24–25 ms |
| submitting thread | 18 ms |
| of it: copies to the card (22 MB) | 7 ms |
| of it: copying back | 3.5 ms |
| card lists (card idle 3–4 ms) | 17–19 ms |
| list threads, CPU (about 8,000 draws and dispatches) | 150–160 ms, 19 µs each |

### Marks
| | now | first mark | after |
|---|---:|---:|---:|
| frame at standstill, mean | 24–25 ms | 16.67 ms | 10 ms |
| submitting thread | 18 ms | 12 ms | 6 ms |
| card lists at 853x480 (the card's floor) | 17–19 ms | 14 ms | 7 ms |
| list threads, CPU per draw | 19 µs | | 5 µs |
| card power at the user's settings | about 110 W | | the limit |

The marks are estimates: the frame is about the longer of the submitting thread and the card's lists, plus hand-offs.

### Track A: the submitting thread
Per-frame memory work is replaced by what the game says.

- **A1. The alias pool is owned by the card** (`DARNER_POOL_OWNED=1`, in progress).
  - Larp: `regions.rs` (`own`, `owned`), `shadow.rs` `owned_copy`.
  - A buffer in the pool gets a card-only copy: never refreshed, its card writes never landed.
  - Removes about 5 MB of copies and the copying back.
  - Before it becomes a default: the frame line's CPU reads of pool memory, by caller, must be 0.
- **A2. Streamed chunks are final from placement to release.**
  - Larp: `streamed.rs`, `finals.rs`. The three pager functions are already detoured for counting (`apps/darner/src/stream_pager.rs`).
  - A copy (buffer, page buffer, texture) inside a placed physical chunk is brought up to date once per placement. It is not looked at again until the chunk is released, replaced, or written by the card.
  - No pager replacement is needed: a chunk is named by its address in the CPU window, and its card-facing address is that plus the distance between the windows.
  - Removes most of the 6.5 MB of window copies and the textures' reads for hashing (3–5 MB).
  - A final copy must not enter a submission's refresh list at all: the list's length is part of the cost per draw.
- **A3. The graphics heap by announcements, then constants in the heap.**
  - `DARNER_HEAP_ANNOUNCE=check` costs nothing, but 500–900 4 KiB parts a run are written without an announcement, at 18 places. Find that writer, then `replace`.
  - Then shaders read constants in the heap (Larp `table_constants`): no fills (about 850 a frame, 2 MB) and no table of its own for a constant view (7,200 a frame).
- **A4. Profile what is left** (`sampler`, `profile-run.ps1`) and cut by what it shows. The 67 submissions a frame each have a fixed cost.

### Track B: the card's floor
- **B0. A new Nsight GPU trace with all defaults, and card power logged beside every timed run.**
  - The last trace (`ngfx-20261204d`) is from before the memory switches.
  - It had: draws 9.7 ms (6.3 ms in 127 slow draws of five large mesh programs), 27 slow dispatches 5.4 ms, copies 2.8 ms, barriers 1.6 ms, gaps 3.5 ms (3,134 drains).
- **B1. Anything shaders still read from PC memory goes to card memory.** A dependent load costs about 920 ns from PC memory and 132–150 ns from card memory. The lists' scratch in card memory alone gave 1.5 ms.
- **B2. Darner's own traffic on the graphics queue** (uploads, compares, fetches for landings) falls with A1 and A2. Confirm in the trace.
- **B3. Shader translation** (the harness in `scarlett-results\harness`).
  - Found: every buffer access makes a handle, clamps, calls `getDimensions`, loads from the stride table and checks the range, none of it hoisted. Wave operations exchange through group-shared memory with two barriers each. Loops are capped at 4,096, and one program runs to the cap every frame (0.7–1.2 ms).
  - Do: per-binding work once at the program's start, lane pairs for wave64 (Larp `emit/wave.rs`), loop limits per program.
- **B4. Barriers and drains.** A frame has 2,700 barrier calls, 800 global UAV barriers and 890 waits; 470 runs between waits are a single dispatch. Keep a barrier only where a dispatch reads what an earlier one wrote. Bound: 2.5 ms, measured with the groups left out.
- **B5. The card's cost per draw** (0.83 µs) comes with C1: bindings that do not change per draw.

### Track C: CPU per draw
- **C1. Descriptors, Larp's model in full.**
  - Larp: `descriptor/stage.rs` (a record's host view is made once and dropped by the event that changes it: "nothing is checked at a use"), `draw.rs` `table_lists`, `Memo`, `Sent` (a table's list is reused while nothing changed).
  - What the measured slices lack: dropping single records at events, lists reused across draws, and the index read once per binding in the shader.
  - Depends on A1 and A2: views stop changing when copies stop being made again.
  - Measure by CPU per draw, and by a drive through the city (10,000–20,000 draws).
- **C2. The driver's recording** is the largest part after C1 (25 % today). Leave out state that did not change, then translate repeated command streams once.

### Track D: memory footprint
The card's memory stood at 95 % of its budget in a drive, and textures came late.

- **D1. The alias pool packed** (Larp `poolheap.rs`): members overlap on the card where the game has them share pages. 1.6 GB → 0.5 GB in Larp's count. Needs A1.
- **D2. Streamed memory native in card memory.**
  - Larp's pager replacement (`crates/darner-gpu/src/pager.rs`: ported, tested, not wired), with the arena of the card's chunks in ReBAR heaps, as the pool of 1e.
  - Streamed buffers are then read where the loader wrote them: no window copies (3.5 GB of card memory) and no upload.
  - Gate: sampling (`DARNER_POOL_READS`) limited to physical chunks must show that the game's CPU does not read them.
- **D3. Two decode modes and a re-encode tool** (decided 2026-12-06). Mode 1, the fallback: BCPack and zlib decoded on the CPU, as now. Mode 2: data re-encoded as GDeflate and decoded by the card. The game's data are byte ranges inside large archives, so the tool writes a side store per archive (a stream file of GDeflate blocks and an index from each original range to its block) and leaves the archive as it is. The tool: an input folder and an output folder to choose, a check for enough free space before it starts, a round-trip check of every block, and no deleting (removing originals is the player's own decision). Darner sits in the game's folder and detects the side store by itself: a range found in an index is served from it, any other range from the archive. Its output is derived from game content and stays on the player's machine. zlib-only ranges are worth re-encoding only where the destination is card memory.

### Track E: the game's own threads
Once Darner's cost is gone the frame rate ends at the game's threads. In the last critical-path trace they already held about 10 ms of a frame's path, beside 4.8 ms of the present thread's spin on its fence.

- **E1. More recording threads.**
  - The game records its parallel render phases on five threads, a count compiled into it. CNF-Larp raises it to eight (`LARP_SUBRENDER_WORKERS`): it moves the per-thread arrays to memory with room behind them, gives an added thread an index the build never used, and replays the setters written out for five.
  - Larp: `apps/larp/src/subrender.rs` (the mechanism), `larp-game/src/subrender.rs` and `subrender_table.rs` (the tables), `larp-loader` `relocate.rs` (`move_data`), `replay.rs`, `after.rs` (`call_after`).
  - Darner has the tables (`crates/darner-game/src/subrender.rs`, `subrender_table.rs`) and not the mechanism or those loader pieces.
  - To check in the port: Darner's own patches of the game's code (`cbv_align`, `write_sites`, `heap_sites`, `descriptor_sites`, `vi_patch`, `frame_rate`) must not touch the instructions it moves, or it must run before them. A step that fails leaves the count at five.
  - It turns the game's async compute off (the game has track slots for eleven contexts). Try that one patch by itself first: it may also remove the card's "mixed" waits between queues (3.4 ms of the card's empty time a frame).
- **E2. Where threads run.**
  - The game's masks are already not passed on (`DARNER_TITLE_AFFINITY=free`, a launch default). Pinned as on the console, the five recording threads share five hardware threads of two and a half cores; that measured 4.7 ms a frame slower on an i9-13900K (one comparison).
  - Larp binds the game's threads and the layer's frame threads to the better cores as a set (`larp-hle` `placement.rs`, `LARP_CORES=fast`). Try that as a mode once E1 is in: eight recording threads change what the fast cores carry.
- **E3. The present thread's spin** on its fence (a `Sleep(0)` loop) costs a core's time, not the frame's. Last.

### CNF-Larp's performance pieces checked against Darner (2026-12-06)
From a read of CNF-Larp's source as packaged in a fork's build of 2026-12-05 (the same base as `cnf-larp-ro`; the fork's own changes are frame generation, input, audio and fixes, none for frame time).

**Not in Darner, added to the tracks:**
- **E1: eight recording threads** (`apps/larp/src/subrender.rs`). The one with the largest reach.
- **A3: fills at the list's close** (`larp-gpu/src/fillclose.rs`). A fill whose source lies in the game's transient pool is done by the recording thread when the game closes the list, not by the submitting thread. Darner does about 850 fills a frame at submission.
- **A2: final copies on a copy queue** (`queues.rs`). Bytes an event says are final go up on a copy queue behind a fence, so no submission waits for them.
- **B3: rules for single programs** (`larp-shader/src/emit/by_hash/`: half-wave group-shared memory, idle group-shared reads, a program's own barriers, batched lane reads, exchanged adds) and whole-wave sections (`emit/wave.rs`).
- **B3: replacement shaders** (`shaders/replace/`, `larp-gpu/src/shader_replace.rs`): hand-written HLSL in place of the translation for 85 programs, by hash. Most are ray-tracing programs with the console's walks as host ray queries; some are wave64 compute programs, among them `CS_WriteRasterClassificationResults` (`b8f3f7979d6bbc50`, 0.5 ms here). None of them is one of the other slow programs of our trace.
- **D: the write-combined heap committed as it is used** (`wcdemand.rs`, hooks on the heap's allocator). With 1e that heap is 2.2 GB of card memory whatever the game uses of it (about 0.9 GB was placed in one run): make its ReBAR heaps as the allocator reaches them.
- **D: streamed mips under handles** (`mips.rs`), buffers whose card memory follows their use (`sparse.rs`), and the game's own streaming budget lowered for a card that fills (`stream_budget`, the pager's `lower_budget`).
- **D3: a store of decoded results** (`larp-hle/src/modules/dstorage/store.rs`): a BCPack request decoded once is a read and a copy in later runs. Cheaper to try than decoding on the card.
- **B: a second host queue for the game's compute queues** (`queues.rs`, waits between the queues met on the card with `ID3D12CommandQueue::Wait`). Still parked (at most 2.2 ms); E1 turns the game's async compute off anyway.

**In Darner already:** textures and their staging buffers cut from blocks (`pool.rs`), buffers made ahead (`ahead`), pooled lists and allocators, the frame-rate patch (30, 60, 120), the game's thread masks not passed on (`DARNER_TITLE_AFFINITY=free`), the card-memory budget.

### Revised plan for the copies and the card (2026-12-06, after `sf-3`, `sc-1` and trace `ngfx-20261206a`)

**What the runs showed**
- The per-frame copies left are not of buffers. They are 6 MiB *windows*: the copies that serve buffer views over streamed memory (3.5 GB of them; buffer copies there are 4 MB). A window covers whatever lies in its 6 MiB, CPU-side (virtual) chunks included, and is refreshed wherever a guard told a write: 6.4 MB a frame in virtual chunks, 2.6 MB in physical chunks not final, 1.5 MB in no live chunk. Nothing shows that the card reads those bytes.
- Final physical chunks are never told written (0 refreshes inside final ranges), and none changed while final.
- On the card the mesh stretch has no drains (2–29 a ms), no reads of PC memory and little card-memory traffic, with the shader cores at 4–5 %: its programs wait on dependent loads at low concurrency. Its large mesh programs have no group-sync barriers. Barrier-emulated wave64 is in two or three compute programs only (441 and 32 barriers in the 0.63 ms and 0.27 ms dispatches).
- Both costs come from one thing: every buffer access goes through a copy found per access.

**Steps**
1. **A window is kept current only where something reads it** (`DARNER_WINDOW_USED=1`). Each window keeps the ranges that views, copies and fills have named; a told write outside them is not copied; a range named for the first time is copied whole then. With the final ranges (`DARNER_STREAMED_FINAL=1`) a named range inside a placed physical chunk is copied once. Needs no pager replacement. Expected: about 10 of the 14–16 MB of copies a frame gone (about 4 ms).
2. **Copies that never change leave the refresh lists**: owned, placed, and final-and-held copies add no entry (9,200 of 9,400 entries a frame copy nothing; about 1.4 ms).
3. **Card, small and backed by the trace:** lane pairs (CNF-Larp `emit/wave.rs`) for the programs with group-sync barriers (about 1 ms); the texture copies by cause (`DARNER_TEXCOPY_STATS=1`, built); per-binding work hoisted in translated shaders.
   - **Reference found in CNF-Larp, and it is the better form of this step:** `larp-gpu/src/pieces.rs` with `apps/larp/src/pieces.rs`. The game`s buffer object holds its CPU memory at +0x18 and the address the GPU reads at +0x38, both written by `gbuf_create_resource` alone. Larp replaces that function: a buffer whose memory is streamed gets a *piece*, card memory at an address of the layer`s own that no CPU memory backs; +0x38 names the piece, so every view the game makes is exact and names the piece. Bytes go up once at the making (a placed buffer`s are final) on a copy queue, again at a vertex copy`s fill, and the piece ends at `gbuf_release` or when the pager takes the memory back. Pieces are packed in large reserved buffers (`sparse.rs`): 611 MB of pieces in a drive as a Series S. No windows, no megabyte views, no write tracking for them. Darner has the hook table entries (not installed), card-owned copies (`Shadow::owned_copy`), the pager`s release events and the fill hook.
   - **Also `larp-gpu/src/rootsize.rs`:** the exact sizes of root views from the engine`s setters (`gctx_set_root_srv`, `cctx_set_root_srv`). If Darner`s megabyte ranges come from views without a size, this alone makes step 1 (`DARNER_WINDOW_USED`) effective.
4. **Write-once stream windows (structural; replaces D2's reason for the pager replacement and revives the tile design without its hard part).** A placed physical chunk gets card memory tile-mapped at its own offset in reserved buffers that span the card-facing window (4 GiB each), filled once at placement on a copy queue, given back at release. Then: a view over streamed memory is an offset, not a copy looked up (no windows: 3.5 GB of card memory becomes the 1.4 GB of physical chunks); nothing is refreshed or guarded there; shaders reach the bytes in one step. With bindings as offsets, runs of draws or dispatches of one pipeline differ only in root constants and can go out as one `ExecuteIndirect` of several records (0.18 µs a record measured, against 0.8–2.7 µs a call now).
5. **The mesh stretch** (5.5 ms) stays unexplained in its concurrency (about 18 draws in flight). Test in the harness before building for it: one mesh-like kernel, dependent loads through today's lookup against through an offset, groups in flight and time per group.

**What this changes in the tracks:** A2 is done as far as it goes (final ranges are right, but the copies were elsewhere); the pager replacement is not needed for the copies; step 4 is the new D2 and feeds C1, C2 and B5.

### Order of work
1. A1: run, picture check, default.
2. B0, in parallel with the port of A2. E1 beside them: it touches only the loader, the app and `darner-game`.
3. A2.
4. B1–B4 by what the trace shows, each a small task, in parallel with A3.
5. C1: design once A2 is in.
6. D1, D2.
7. C2, D3, E2, E3.

### Parked or dropped
- **The tile-mapped page store** (`docs/1c-page-tiles.md`): not needed for the copies; D2 covers the memory.
- **The pager replacement as a way to remove copies:** moved to D2.
- **`DARNER_TABLE_LISTS` and `DARNER_TABLE_STAGING` as built:** off; C1 replaces them.
- **A second compute queue:** at most 2.2 ms.
- **Decoding the game's inline command packets:** the game's threads spend 2–3 % of their time in Darner's calls.

### What to expect
- **After A1–A3:** the submitting thread goes from 18 to about 9–10 ms. The card then sets the frame at about 19–20 ms, unless track B has moved it.
- **16.67 ms** needs the card's floor at about 14 ms: B1–B3.
- **Beyond that** the frame rate ends at the game's own threads, which track E widens. They had about 10 ms of the critical path in the last trace, measured with Darner's overhead around them. Measure again after A and B (`sampler\batch-w3.ps1`).

## Roadmap of 2026-12-05, with what was built from it
1. **Finish 1e:** open problems 1 and 2, then several runs on and off for the tail, then a picture check by a person. Then make it a default candidate.
2. **CNF-Larp descriptor model.** The biggest cut in per-draw CPU.
   - What it is: the host heap mirrored in console slot order, one host view per 32-byte console descriptor made once and cached, and tables as per-draw lists of u32 host-slot indices read by shaders through one raw SRV.
   - Larp's sources: `tablefill.rs`, `descriptor/stage.rs`, `draw.rs` (`Built`, `stage_lists`, `stand`, `Memo`, `Sent`), the shader ABI in `larp-shader/src/emit/mod.rs`.
   - It removes tables of their own, record hashing and heap sync. It also answers why mirroring tables in place broke (`DARNER_TABLES_RAW_CBV`: slots rewritten between draws).
   - Bump the shader cache. Keep clear of host slots 230–241 and 250–255.
   - **First slice done, not run in the game yet (`DARNER_TABLE_LISTS=1`, off by default, on `rebar-upstream`):**
     - **Shader ABI:** a view loaded through a `Table` root at heap index `i ≥ TABLE_LIST_BASE` (2^24) is the slot in dword `i − 2^24` of the root SRV `t249` (`SLOT_TABLE_LISTS`). Below the base it's `i` itself.
       - Mirrored tables keep their dword and cost one compare plus one load that isn't used.
       - It lives in one place, `Lower::table_listed`, called from `heap_index` and `fetched_index`.
       - The shader cache keys it only while the switch is on.
       - GPU test: `a_listed_table_reads_its_views_at_the_slots_of_its_list`, a list that swaps two entries swaps the textures sampled, on hardware and WARP.
     - **Host:** a table of its own only because it holds constant views becomes a list. Each constant view gets a dynamic slot of its own; every other entry is the title's slot, kept current by `table_entry` as for a mirrored table.
       - The stage's lists go in the list's scratch. A stage with no lists binds 256 bytes of zeros.
       - Counted on the "made as lists" frame line.
     - Next:
       - a run on and off, comparing dynamic slots per frame, `TABLES` made, and the "no free dynamic descriptor slots" warning;
       - a picture check;
       - then staging (below).
   - **Staging, code done, never run (`DARNER_TABLE_STAGING=1` with `DARNER_TABLE_LISTS=1`; off by default, on `rebar-upstream`):**
     - **What becomes a list:** a table that runs past the host's copy of the heap (`needs_snapshot`) and has no unordered views and no root-indexed entries.
       - Entries inside the copy are the title's slots, kept current by `table_entry`.
       - Constant views get slots of their own.
       - Every other entry is the slot staged for its record. A slot with no view is staged as a null view.
     - **The cache:** `darner-gpu` `table_staging` maps each record (tag, view, generation) to an immutable host slot, one cache per host heap.
       - Each list holds the staged slots it names until its dynamic slots are given back.
     - **Going stale:** when `VIEW_EPOCH` or `shadow::changes` moves, or the cache reaches 8,192 slots, every slot goes stale.
       - A stale slot is never handed out again. It's given back once the last list holding it has run.
       - A slot made while the counts moved, or a texture view not made yet (which takes `table_slot_unmade`'s path), stays the list's own.
       - Not keyed per resource: the three `VIEW_EPOCH` sites name a resource, not a record range. Refine only if the "all stale" count on the frame line comes every frame.
     - **Test:** the cache's life cycle (`table_staging`).
     - **Next:** a run with the "staged views" line (asked for, found staged, staged anew, all stale) and the "made as lists" line, then a picture check.
3. **Announced heap writes** (parallel to 2): Larp's `heap_events.rs` and `heapfeed.rs` semantics feed Darner's `heap_twin` in place of its write-watch `sync`.
   - Copies ordered per submission, not written straight into the mapped twin.
   - Port Larp's heap model check with it.
   - Watch that `write_sites` and `DARNER_CBV_ALIGN=2` don't change what the announced ranges mean.
   - **Code done, never run (`DARNER_HEAP_ANNOUNCE=check|replace`, with `DARNER_HEAP_TWIN=1`; off by default, on `rebar-upstream`):**
     - **Detours:** `apps/darner/src/heap_events.rs` is CNF-Larp's `heap_events.rs`, ported with only its sink changed. All 17 detours are placed before the title runs, and only when the switch is set. The hook table and the detour code match CNF-Larp's byte for byte.
     - **Where the ranges go:** `darner-gpu` `heap_announce` keeps one atomic bit per 4 KiB part of the twin. No lock and no allocation on title threads.
     - **Darner's own writes** count as announced: `copy_mapped` into title memory, the relay's `Written` values and `heap_twin::ours`.
     - **`check`:** the twin still syncs by write-watch. At each flip, the parts write-watch found are compared with the announced ones, in kept-up chunks only, with the transient pool and the card's own ranges left out (as Larp's check does). The frame line counts misses by region and announcements nothing wrote.
       - The compare lags one window, because write-watch only reports a write at the next sync, and that sync can come after the flip. A miss is a part written now that was announced neither now nor in the window before. An announcement counts as unwritten only if neither its window nor the next one wrote it.
       - Windows with a write of ours of unknown range (`Step::Run`) are counted apart, with their misses.
       - A test (`darner-game`) checks that no other change to title code (build patches, `DARNER_CBV_ALIGN`, write sites) overlaps a hooked entry.
     - **`replace`:** a sync copies the announced parts. A chunk's first sync, and any sync after a write of ours with no known range (`Step::Run`), still ask the kernel; the frame line counts those.
     - **Risk:** a wrong offset in a detour reads a wrong address on a title thread and can crash the game at start.
     - **Next:**
       - one run with `check`;
       - `replace` only once the misses are near zero;
       - then the ordering fix: copies from staging on the submission's queue, through the `own`-list machinery, rather than CPU writes into the mapped twin (heap_twin risk 1).
       - The heap model check is the `check` level.
4. **Constants read in place** (Larp `table_constants`, `CONSTANTS_IN_HEAP`), once 2 and 3 exist. Then retire `CBV_ALIGN`, `port_cbv` and most fills.
5. **1c, the card-facing window** (`0x780270000`): card copies per physical page, tile-mapped into 4 GiB windows that overlap by 2 GiB.
   - Remaps become batched tile mappings, one call a frame.
   - Writes are fed by DirectStorage and by announcements (step 3), not guards.
   - Weigh Larp's `pager.rs` (one arena for both windows) as the alternative. Larp's `poolheap.rs` packs the render-target pool as overlapping placed resources: 1.6 GB → 476 MB.
   - This removes most of the 9 ms of copies.
6. **Smaller Larp pieces:**
   - `rootsize` (exact root-view sizes);
   - `wcheap`, `bufobj`, `finals`, `streamed` (data declared final, buffer unlocks);
   - the wave64 rule registry by program hash (optional: Darner's own wave64 work is further along).
7. **The card's 18.5 ms** (needed for 16.67 ms once the CPU side is done):
   - leave out the shadow-tile balance program (about 1.2 ms; check the picture at night, inside and with moving shadows);
   - barriers and drains (up to about 2.5 ms);
   - shader translation: hoist the per-access stride-table load and bounds check out of loops; cheaper wave64 (groupshared exchange with two barriers per wave op today); drop the extra barrier on groupshared accesses.

   A comparison harness (HLSL compiled for the console and translated, against the same HLSL compiled for the PC, run side by side) showed these costs.
8. **Later:**
   - translating repeated command streams once, with `ExecuteIndirect` batching for driver recording (about 25 % of list-thread time);
   - decoding the game's inline command packets instead of 45,000–60,000 calls a frame;
   - DirectStorage decoding on the card (GDeflate, or BCPack as a compute shader) for the moving case.


## Roadmap as of 2026-12-07, 09:30

**Where things stand.** The frame is set by the card: 21-25 ms on the route at native 1440p and 28-29 ms in the user's drives, at 185-202 W and about a fifth of its shader cores occupied; the submitting thread takes 10-12 ms. A capture shows about one wait-for-idle per compute dispatch (2,403 waits, 2,355 dispatches, 2,488 barrier calls a frame); the layer's own marked work on the card is 2.8 ms. The card time is about the same at 480p, so it follows the waits in the list chain, not the pixels. Hardware ray tracing: 390 of 396 loops lift automatically; the in-place host (structures built in the game's own structure memory, ported from CNF-Larp) now builds and binds on the route (339,570 binds answered, 87 empty); its picture is not judged yet. Ray tracing stays off by default; the host default is `legacy` until the picture is judged.

**Merged on 2026-12-07 (morning), without per-fix testing (ported, proven code):** streaming and loader fixes; nine graphics-host fixes; DualSense; the audio ring keeping; the weather fix (off; F1 row); the input method detached; key taps (off); the filled-levels clamp against black and flickering textures (on); the black-squares fix (on); F1 rows for about 35 player switches; the passes left out run again (the water's tiled light, heat haze, the triangle heap's defragmentation); the shadow tile program without its own loop cap; integer textures and far early-outs (off); barrier counter by cause, barrier batching, group moves, the clamp ring (off until measured).

**Order of work**
1. **The playtest build.** Pictures of ray tracing off, legacy and in place at the standstill; in place becomes the default host if it is equal or better. The cost and the picture of the passes that run again; whichever costs too much goes back behind its switch. The offline compile for the user's own switch sets, so that the drive does not compile. Then the user drives (the house interior, water, late textures, black squares), then the push on the user's word.
2. **The card.** The batching's self-check, then one route pass that flips `DARNER_BARRIER_BATCH`, `DARNER_GROUP_MOVES`, `DARNER_CLAMP_RING`, `DARNER_CARD_AWAKE`, `DARNER_SWEEP_AHEAD` and `DARNER_SETTLE_UNLOCKED` in the run, read with the barrier counter by cause. What gains becomes a default. If the waits are the game's own between dependent dispatches, the next lever is passing those waits with their groups (a wait only for what the next work reads), then a capture with per-action timing. `ngfx-run.ps1` must end the game after its export.
3. **Translator batch 4** (done on branches, one retranslation): unsigned typed-buffer loads for three programs, the retry of a pipeline the driver refuses, the AMD lowering changes (on only on AMD), and the last three ray-tracing loops (the full-resolution shadow rays) by taking the two-wave form where the folded form refuses a walk. If the two-wave form does not validate for them: a per-half projection of the folded loop (several days), later.
4. **larpcity's update** (46 commits, 10 missing in ours, being ported): root constants over the changed words only and the clamp shader's shortcut (both off until measured in instructions per draw and card time), residency tiers, DualSense trigger strength, small fixes. The build number in the title bar follows the build date.
5. **The submitting thread under 10 ms with ray tracing on**, measured without the harness's `DARNER_REF_STATS`; the costs of the two new on-by-default fixes (`DARNER_FILLED_LEVELS`, `DARNER_SLOT_REMAKE_SAME`) in a run.
6. **Ray tracing, the rest:** an equivalence check of lifted walks; under the in-place host a refused loop has no console structure to walk (say so in the log; a fallback); DLSS Ray Reconstruction.
7. **Late textures:** what remains is bursts in which the texture pass runs out of time; look again after the filled-levels fix in a drive.
8. **CPU per draw:** table buffers cost card time as built (+5.7 ms): a redesign before they come back.

**Set aside by the user:** larpcity's missing features (settings page, first person, languages, frame generation), flashing distant trees, the offline re-encoding of ray-tracing structures, the texture converter and decoding on the card, memory, the cleanup of switches that gained nothing.

**Measuring rules learned today.** An offline compile must be made from the log of a run of the same kind (the launcher sets `DARNER_EXACT64` differently with ray tracing on; `sampler/preload-run.ps1` follows that). The log line "shader translated" is written for cache hits too. After `preload --all` the game starts some seconds later (a 1 GB pipeline library): the standstill's start press now repeats.

## Roadmap as of 2026-12-07, 11:30 (supersedes the 09:30 section where they differ)

**What the late morning showed**
- Flickering and late textures on the route came from the black-squares port (`DARNER_SLOT_REMAKE_SAME`: 43,645 slots made again in one pass): off by default now. If wanted back: only texture views, only where the texture behind the slot really changed.
- Flickering shadows with today's restored passes: none with all three left out, none with the heat haze alone left out, none with the water's tiled light alone left out, still there with only the heap defragmentation left out. So the heat haze AND the water light are both suspects (the flicker is intermittent; each was seen clean once). The heat haze is left out by default again; the water light is still on: decide after one more look, or leave both out for the playtest.
- Water flickers (not caused by the water light pass). Not yet known whether it is from today.
- The card: the clamp shader's shortcut (`DARNER_CLAMP_FITS`, from larpcity) is the first measured gain: -2.1 ms of 22, in every cycle. Small: `DARNER_SWEEP_AHEAD` (-0.5 ms, frames over 40 ms down in every cycle), `DARNER_ROOT_ARG_RANGE` (-0.5). Unclear: `DARNER_SETTLE_UNLOCKED`, `DARNER_CLAMP_RING`. Nothing: `DARNER_GROUP_MOVES`, `DARNER_CARD_AWAKE`. Barrier batching glitches (its self-check finds one work site without a hook each frame). The barrier counter: the game's own waits are the largest share of barriers before dispatches (460 a frame), then our binds between written and read (350), then clamps (140).
- Today's build is about 3 ms slower on the route than this morning's; the filled-levels clamp may be half of it. Not yet measured on a quiet machine.
- Our automatic ray-tracing lift against Larp's hand-written shaders (`scarlett-results/rt-lift-compare.md`): masks and ray lengths agree; alpha-tested hits never committed in 166 of 240 bodies (no ray-traced shadows from foliage and fences). Fixed on a branch (370 of 370 bodies commit; per-lane opacity; own-lane reads; a guard on bad rays): translator batch 5, not merged.

**Order of work**
1. **A playtest build that is clean.** Rebuild both exes at the head (the exes on disk are one commit behind: heat haze still on). Then, with the user watching, route passes for: the shadow flicker (plain; the water light out), the water flicker (`DARNER_UINT_CLASSIFIERS=0`; the shadow-tile loop cap back; `DARNER_FILLED_LEVELS=0`; and this morning's commit as the reference if none is calm). Every default that flickers goes back behind its switch. Then quiet timing passes for what today's defaults cost (filled levels, the water light, the removed loop cap), and the user's playtest, then the push on the user's word.
2. **The card.** Confirm `DARNER_CLAMP_FITS` alone (about 10 cycles, picture judged) and make it the default; the same for `DARNER_SWEEP_AHEAD`, `DARNER_SETTLE_UNLOCKED`, `DARNER_CLAMP_RING`, `DARNER_ROOT_ARG_RANGE`. Never more than two switches in one in-run pass. Then the game's own waits passed with their groups (the largest share), and the unhooked work site of the barrier batching (the backtrace is in `bb-check-1`).
3. **Translator batch 5** (ray-tracing lift fixes): merge, offline compile for the ray-tracing switch sets, the picture with ray tracing on against `DARNER_HW_RT_LIFT_FIXES=0` (shadows of foliage and fences, near and far), the card cost of the alpha tests. Then the shadow program that does not translate (`TraceShadowRays_FullAdaptive`: registers that hold a mask on some paths and data on others).
4. **The heat haze and, if guilty, the water light, fixed** so they can run by default again; the black-squares fix narrowed.
5. As before: the submitting thread under 10 ms with ray tracing on (it is 7.9-9.2 ms at the standstill now); DLSS Ray Reconstruction; the texture pass's burst lateness; table buffers redesigned.

**Rules learned today:** an offline shader compile beside a timed pass spoils it (memory pressure); the standstill cannot show streaming faults (flicker, lateness): judge defaults on the route with the user watching; ported fixes that are on by default in the reference are not automatically right for this engine: two of today's (slot remake, heat haze) had to go back off.
