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

## Roadmap (in order)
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

## Expected effect
- **Standstill:** the submitting thread could go from about 20 to about 10–12 ms, after which the card limits the frame at about 19–20 ms. Reaching 16.67 needs step 7 too.
- **High draw counts:** step 2 is what keeps the frame flat.
