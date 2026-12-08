# Ray tracing: the port source against Darner (roadmap C10)

This compares how the port source and Darner `Main` 33ff92cc4 turn the title's
ray tracing into the host's DXR 1.1 ray tracing. It lists what the port source does
differently, which of those differences should make Darner faster or
lighter, and which Darner file a port would change.

Files read:

| The port source (`reference/port-source/`) | Darner 33ff92cc4 |
|---|---|
| `crates/*-gpu/src/rt.rs` (host structures) | `crates/darner-gpu/src/hwrt.rs` (host structures) |
| `crates/*-gpu/src/bvh.rs` (the builder's calls) | `crates/darner-hle/src/modules/xboxbvh.rs` (the builder's calls) |
| `crates/*-shader/src/emit/sites.rs`, `emit/rayquery.rs` (walks to ray queries) | `crates/darner-shader/src/emit/rayquery.rs` (loops to ray queries) |
| `crates/*-shader/src/bvh.rs` (node format) | `crates/darner-shader/src/bvh.rs` (node test reference) |
| | `crates/darner-gpu/src/dxr.rs` (size answers, software builder only) |

Background on the title's structures, the software walk and the
`DARNER_HW_RT` switches is in [fork-ray-tracing.md](fork-ray-tracing.md); it is
not repeated here. "The builder" below is the title's `XboxBvhBuilder.dll`.

How to read it:

- Each item says what the port source does, what Darner does, and why one is better.
  `file:line` points at the code read. Paths starting with `ported` are under
  `reference/port-source/crates/`.
- "Inferred" marks a reason or effect worked out from the code, not written in it.
- Gains: nothing here was measured for this document. A number is quoted only
  when it is written in one of the two code bases, and its source is named.
- "Would change" names the Darner files a port touches. Items that belong to
  roadmap task **A6** (reserved/tiled memory, the port source `sparse.rs`) or to **track B**
  (the port source's hand-written replacement shaders) are marked so and only described.

## The two designs in short

Both replace the builder's calls with host DXR builds, remap the instances of
top levels to host bottom levels on the card, and turn the title's traversal
loops into `RayQuery`. The big difference is where a structure lives:

- **The port source:** the title's structure memory *is* the host's. The port source hooks the two
  title functions that hand out and give back structure memory, so every block
  the title allocates is a host buffer and the title gets its card address
  (the port source `*-gpu/src/rt.rs:29-40`, `*-gpu/src/bvh.rs:1-16`). A build goes
  to its destination address as it is. The title's own allocator, budget and
  frees manage the host bytes, because the prebuild answers with host sizes.
- **Darner:** the title's structure memory stays the title's. Darner keeps a
  map from console address to its own host buffer (`hwrt.rs:5-10`,
  `alloc_or_reuse_as` `hwrt.rs:3691`) and manages that memory itself: placed
  heaps, a budget, least-recently-used eviction and rebuilds
  (`hwrt.rs:1128-1189`, `hwrt.rs:2530-2560`).

Most items below follow from that one choice.

## 1. Structure memory and placement

### 1a. Structures built in the title's own blocks (C-new, with A6)

- **The port source:** `xmem_alloc_wc_256_or_break` and `xmem_free_bvh` are detoured
  (`apps/*/src/hooks.rs:1843-1880`; their per-build places in
  `*-game/src/hooks.rs:1213-1226`). `block()` makes a host buffer and returns
  its card address (`rt.rs:1431-1469`); `freed()` ends the records in it and
  releases it after the work in flight (`rt.rs:1477-1527`). A build checks that
  the host size fits the range the title gave it, else it is refused and
  counted (`placed()` `rt.rs:1559-1592`, `range_at()` `rt.rs:1533-1557`). Ranges
  of the title's arena are found through the arena's own vtable entries
  (`*-gpu/src/bvh.rs:187-215`).
- **Darner:** only the builder's 12 exports are replaced
  (`xboxbvh.rs:130-185`); the title's memory functions run as they are. Each
  structure gets a buffer of Darner's own keyed by the console address
  (`hwrt.rs:3691-3792`). Darner learns that a structure is gone only when the
  title frees or unmaps the memory pages (`title_memory_freed`,
  `hwrt.rs:5882-5885`), not when the arena reuses a range (inferred: nothing in
  `xboxbvh.rs` or `hwrt.rs` sees the arena's frees).
- **Why the port source's is better:** no second memory manager. Darner's own comment
  records the cost of not knowing when structures go: "AS memory 370 MB at 3
  min, 1,583 MB at 20 min" on an RTX 4090, then a budget and eviction were
  added (`hwrt.rs:1130-1141`). An evicted bottom level that an instance names
  again is built again (`hwrt.rs:1136-1137`, `blas_work` `hwrt.rs:4412-4419`):
  extra builds the port source does not make. The port source's own note: host structures were
  144.1 MB in one run and 229.4 MB in another (`rt.rs:124-125`; another card
  and scene, so not comparable with Darner's figures).
- **Darner already has the means:** per-build places with expected bytes live
  in `darner-game` (`CbvAlign` in `crates/darner-game/src/lib.rs`), and
  `crates/darner-loader/src/cbv_align.rs:1-19` checks and patches such places.
- **Note:** the port source makes these blocks reserved buffers mapped chunk by chunk
  (`structure_buffer` `rt.rs:1390-1424`, `BLOCK_CHUNK` `rt.rs:134`). That part is
  **A6**. Without it the port source makes them whole buffers (`rt.rs:1398-1405`), so the
  C-item does not depend on A6.
- **Would change:** `crates/darner-hle/src/modules/xboxbvh.rs` (arena entries),
  `crates/darner-gpu/src/hwrt.rs` (blocks, placement, frees; the budget, LRU
  and backlog could then be reviewed), `crates/darner-game/src/lib.rs` (the
  build's places), the loader code that places detours.

### 1b. Small structures share buffers on 256 bytes (C-new)

- **The port source:** a rehydrated (prebuilt) structure takes a 256-byte-aligned range
  of a 4 MiB slab; a structure over half a slab gets its own
  (`SLAB` `rt.rs:1197-1203`, `Lease::take` `rt.rs:1261-1293`). Built
  structures lie in the title's blocks (1a), also on 256 bytes.
- **Darner:** every bottom level is its own placed resource in 64 KiB units
  (`BLAS_HEAP_UNIT` `hwrt.rs:2543`, `place_blas_buffer` `hwrt.rs:3015-3064`),
  and refittable ones are committed buffers by default
  (`DARNER_HW_RT_REFIT_COMMITTED`, `refit_committed` `hwrt.rs:2960-2979`,
  `create_blas_buffer` `hwrt.rs:2981-3013`). So each bottom level takes at least
  64 KiB and one `CreatePlacedResource` or `CreateCommittedResource` call.
- **Why the port source's is better:** fewer bytes for small structures and no resource
  creation per structure. Darner's comment on refits explains why refittable
  ones are committed: an RX 7900 XTX page-faulted on refits in reused heap
  units (`hwrt.rs:2960-2965`). A port must keep that in mind (in the port source, an
  update writes in place, `rt.rs:3212`).
- **Gain:** memory expected; speed not measured.
- **Would change:** `crates/darner-gpu/src/hwrt.rs`.

### 1c. Scratch is the title's (C-new, small)

- **The port source:** the prebuild tells the title the host's scratch sizes
  (`rt.rs:2644-2650`), and a build uses the range of the title's scratch buffer
  the call names (`title_scratch` `rt.rs:2058-2090`). Only rehydrates, which the
  title gives no scratch, use a buffer of the port source's (`rt.rs:3268-3281`).
- **Darner:** the title is told 256 bytes of scratch (`hwrt.rs:5612-5617`); each
  wave of builds leases its own (`hwrt.rs:4011-4016`), and so does each top
  level (`hwrt.rs:5201-5203`).
- **Why:** the port source's needs no lease per wave and keeps the title's memory budget
  honest. Inferred gain: small.
- **Would change:** `crates/darner-gpu/src/hwrt.rs`.

### 1d. Structure buffers kept out of streamed memory's address range (with 1a only)

- **The port source:** a structure buffer whose card range meets the streamed-memory
  window is set aside and another is made (`structure_buffer`
  `rt.rs:1377-1424`), so a card address and a streamed-memory address never
  name the same thing, and the title's own window test on a top level's view
  address stays false.
- **Darner:** not needed while structures are named by console address.
- **Would change:** `crates/darner-gpu/src/hwrt.rs`, only together with 1a.

## 2. Geometry inputs

### 2a. Packed indices and quantised positions decoded on the card (C-new)

- **The port source:** the console's packed index format 53 and quantised vertex format
  16 are decoded by two compute passes on the title's list, before the builds
  (`DECODE` `rt.rs:3685-3730`, `POSITIONS` `rt.rs:3746-3783`, dispatched in
  `record_jobs` `rt.rs:2897-2945`). The CPU reads only a 12-byte header and the
  block records to size the input (`packed_indices` `*-gpu/src/bvh.rs:45-77`).
- **Darner:** both are decoded on the CPU into an upload stage: format 16 at
  every build that prepares the geometry (`hwrt.rs:4721-4724`,
  `decode_title_quant24_vb_read` `hwrt.rs:829`), format 53 with a cache for
  dynamic bottom levels and without one for rehydrates (`hwrt.rs:4788-4810`,
  `cached_meshlet_ib` `hwrt.rs:3908`, `decode_title_meshlet_ib_read`
  `hwrt.rs:613`). For plain index buffers the CPU also scans the indices for
  their maximum (`hwrt.rs:4859-4900`).
- **Why the port source's is better:** the CPU work goes away. Darner's own comments give
  its size: "14,763 builds and 2,319 rehydrates (11.3 s of CPU preparation)"
  with hitches of 0.46-3.7 s (`hwrt.rs:1465-1468`), and "4.7 s of 7.9 s of BLAS
  prep" in the meshlet cache's misses (`hwrt.rs:3053-3061`). Those are Darner
  runs before later fixes; how much is left today is not measured.
- **Would change:** `crates/darner-gpu/src/hwrt.rs` (`prepare_triangles`,
  the decode functions, the meshlet cache).

### 2b. No copy of every input at every build (C-new, needs care)

- **The port source:** a build reads the host copies of the title's index and vertex
  buffers directly (`geometry` `rt.rs:2664-2745`). Nothing is copied for plain
  formats.
- **Darner:** every plain index buffer is copied on the card with out-of-range
  triangles made `0,0,0` (`clamp_ib`), and every float vertex buffer is copied
  with far or non-finite positions made NaN (`copy_vb`), at every build and
  refit (`SANITIZE_HLSL` `hwrt.rs:977-1028`, calls `hwrt.rs:4944`, `hwrt.rs:4968`;
  why: `hwrt.rs:17-26`).
- **Why the port source's is faster:** no extra dispatch, write and read of every input
  per refit (inferred). But Darner added the copies against device removals
  (#3706, `hwrt.rs:17-26`); the port source has no such guard. A port should keep the
  guard where inputs can be bad, for example only on full builds, or only
  where the CPU check finds an index past the count. Which is safe is not
  known.
- **Gain:** expected on the card for scenes with many refits; not measured.
- **Would change:** `crates/darner-gpu/src/hwrt.rs`.

### 2c. Transforms read at the call (Darner already has it)

- **The port source:** each geometry's 3x4 transform is read at the build call and put in
  the list's upload memory (`place_transforms` `rt.rs:2781-2819`; why:
  `rt.rs:1966-1971`).
- **Darner:** reads the transform through its shadow at execution, and a build
  deferred past its frame uses a copy taken at the call
  (`hwrt.rs:4974-5008`, `DARNER_HW_RT_TX_COPY`). Same result; nothing to port.

### 2d. Procedural geometry (Darner has more)

The port source refuses procedural (box) geometry at the prebuild, answering 0, so the
title builds nothing for it (`describe` `rt.rs:2521-2524`). Darner builds it
(`prepare_aabbs` `hwrt.rs:4642`). Nothing to port.

## 3. Update or rebuild

### 3a. Top levels updated when the title asks (C-new, small)

- **The port source:** an update (`PERFORM_UPDATE`) is kept for any level, top levels
  included, when a structure that allows updates stands at the destination;
  else it becomes a full build (`rt.rs:3058-3066`), written in place
  (`rt.rs:3212`).
- **Darner:** top levels are always rebuilt in full; the update bit is cleared
  (`hwrt.rs:5053-5056`). Bottom levels are refitted (`job_of`
  `hwrt.rs:4379-4391`).
- **Why:** an update costs the card less than a build (inferred; general DXR
  knowledge, not measured here). Darner's comment says the full rebuild avoids
  "stale instance-count / source-mismatch hazards" (`hwrt.rs:5055-5056`): a
  port must keep the instance count equal to the standing structure's, or
  rebuild.
- **Would change:** `crates/darner-gpu/src/hwrt.rs` (`execute_build`).

### 3b. Rehydrated structures keep the title's flags (check)

- **The port source:** a rehydrate is built with the title's flags, the update bit cleared
  (`rt.rs:2146`).
- **Darner:** a rehydrate is built with `PREFER_FAST_TRACE` only
  (`hwrt.rs:5762`). Which gives faster traces depends on the title's flags,
  which were not read for this document. Not a port item until they are.

## 4. Compaction and size answers

### 4a. Real compaction (C-new, memory)

- **The port source:** a build that allows compaction writes its compacted size into a
  post-build buffer on the same list (`rt.rs:3296-3314`); the size goes to the
  title's slot when the list has run (`give_sizes` `rt.rs:3354-3416`), and a
  compacting copy compacts the host structure to that size (`copied`
  `rt.rs:2161-2275`). A copy larger than the range the title gave is refused
  (`placed` `rt.rs:1559-1592`), so a late or wrong size cannot overwrite a
  neighbour.
- **Darner:** the compacted size answered is the full size told at the
  prebuild (`postbuild_answer` `hwrt.rs:5636-5659`), and a copy is an alias of
  the same buffer (`execute_copy` `hwrt.rs:5436-5463`). No bytes are saved.
  Darner's reason: host sizes not on 256 bytes gave misaligned views on NVIDIA
  (#3706, `hwrt.rs:5643-5651`).
- **Why the port source's is better:** compacted structures take less card memory. Speed:
  the compaction copy costs some card time; the trace speed of a compacted
  structure is not known to differ. Only sensible with 1a, where the title
  places what follows a structure on its own 256-byte steps (inferred from
  `*-gpu/src/bvh.rs:196-199`).
- **Would change:** `crates/darner-gpu/src/hwrt.rs`.

The stale-size problem of the software builder (fork-ray-tracing.md, "Known
gaps"; `dxr.rs:1-20`) does not arise on either hardware path in the same way:
Darner answers a fixed size, the port source refuses a copy that does not fit.

## 5. Top levels: instance remap

Same idea in both: a compute pass copies the title's instance descriptions,
replaces each bottom-level address by the host one from a table, and masks an
instance whose bottom level is unknown (the port source `INSTANCES` `rt.rs:3784-3834`,
sorted table and binary search; Darner `REMAP_HLSL` `hwrt.rs:1778-1891`, hash
table with linear probing).

Differences, small:

- The port source's table holds the live bottom levels, 16 bytes each, made again only
  when a bottom level changed (`live()` `rt.rs:996-1040`). Darner's table has
  at least 4,096 slots and twice the live, waiting and evicted bottom levels
  plus 1,024, rounded up to a power of two (`hwrt.rs:5088-5091`); it is written
  to upload memory at every top-level build (`fill_blas_table`
  `hwrt.rs:3794-3846`). With 1a, the port source's table also maps most bottom levels to
  themselves (built structures are named by their card address).
- Darner also marks used slots and reads them back for the LRU
  (`hwrt.rs:1840-1845`, `hwrt.rs:5096`), and copies 32 bytes of counts back at
  each top-level build (`hwrt.rs:5296-5302`). The port source has neither (no LRU).
- **Gain:** expected small (upload bytes per top-level build). Worth doing only
  after 1a, which removes the LRU.
- **Would change:** `crates/darner-gpu/src/hwrt.rs`.

The port source's pass also writes, per instance, where that bottom level's copy of
positions lies (`rt.rs:3812-3832`). That array is for the replacement shaders:
**track B** (section 8).

## 6. When builds run, and barriers

- **Recording:** both record the builds on the title's list, in its order
  (the port source `record` `rt.rs:2858-2877` through `crate::list::with_recording`;
  Darner `record_hwrt` `crates/darner-gpu/src/list.rs:242-244`). Same.
- **Barriers:** the port source puts one UAV barrier before all builds of a call (it covers
  the decodes, the instance passes and skinned vertices written earlier on the
  list) and one after (`rt.rs:3285-3317`). Darner puts one UAV barrier after
  each wave (`hwrt.rs:4061-4064`), waves of at most 64 builds or 16 MiB of
  inputs (`CHUNK_BUILDS` `hwrt.rs:1482-1483`), plus state transitions of the
  sanitised copies before and after (`flush_blas_batch` `hwrt.rs:4100-4146`).
  Darner's chunks exist for device-removal markers (`hwrt.rs:4494-4518`).
  Gain of fewer barriers: expected small, not measured.
- **Per-frame budget (Darner has more):** Darner gives at most 256 builds,
  64 MiB of inputs and 2,048 refits a frame; the rest wait, their instances
  masked (`hwrt.rs:1461-1483`, `blas_work` `hwrt.rs:4398-4519`). It was added
  against multi-second hitches and timeouts (`hwrt.rs:1465-1472`). The port source builds
  everything at the call. With 2a the CPU part of those hitches should shrink
  (inferred), but the card's part does not. Not a port item; keep Darner's.

## 7. Shader side: walks to ray queries

### 7a. How the walks are found

- **The port source:** a table of sites by program hash, written by hand: entry and exit
  blocks, the node tests, the registers of the ray and of the results, the
  candidate body of non-opaque hits, as code offsets
  (`*-shader/src/emit/sites.rs:9-30`, `TABLE` `sites.rs:304`). Seven programs
  are listed (`sites/table.rs`, seven `hash:` entries). Every listed fact is
  checked against the code first; a program that fails a check keeps its walk
  (`sites.rs:32-50`, `plan` `sites.rs:733`). A site without a body becomes one
  query; with a body, a `Proceed` loop around the title's own body
  (`sites.rs:52-56`, lowering `*-shader/src/emit/rayquery.rs:1-28`).
- **Darner:** a general matcher for two loop shapes (per-lane stack; wave-shared
  top level with per-lane bottom level) that finds the same facts in any
  program, including non-opaque callbacks and accumulators
  (`darner-shader/src/emit/rayquery.rs:1-19`, `rayquery.rs:126-160`). A query
  it cannot account for keeps the software walk (`rayquery.rs:17-19`), which
  with hardware RT misses every node (`hwrt.rs:66-70`).
- **Difference:** the port source covers fewer programs by table and leaves the rest to
  its replacement shaders (track B, section 8); Darner covers any program its
  matcher accepts. Which emits faster code for the same program was not
  compared instruction by instruction; no speed item is proposed. A useful
  check (not done here): for the port source's seven hashes, does Darner lift every loop?
  Darner's log line "ray queries lifted N of M" per program gives it
  (fork-ray-tracing.md, "On the card's ray-tracing hardware").

### 7b. Invalid rays are not traced (C-new, safety)

- **The port source:** before `TraceRayInline` it tests that t min, t max, origin and
  direction hold no NaN and that t min <= t max; a lane that fails gets a miss
  (`ray_valid` `*-shader/src/emit/rayquery.rs:194-202`, used at
  `rayquery.rs:120` and `rayquery.rs:232`).
- **Darner:** no such test was found before its `TraceRayInline`
  (`darner-shader/src/emit/rayquery.rs:7022-7037`; a search of the file for
  ordered/NaN compares found none: a search, not a full read).
- **Why:** the result of tracing such a ray is not defined by DXR (inferred from
  general DXR knowledge, not from this tree); a guard is cheap. A candidate
  against device removals of the #3706 kind, not a speed item.
- **Would change:** `crates/darner-shader/src/emit/rayquery.rs`.

### 7c. Same in both

- Constant ray flags go to `AllocateRayQuery` in both (the port source `rayquery.rs:124-125`;
  Darner `rayquery.rs:6924`).
- The structure is bound by root view (the port source `SLOT_RTAS` 248, four views,
  `sites.rs:310-316`; Darner `t230..t241`, fork-ray-tracing.md), or through the
  view heap (the port source `show`/`heap_structures` `*-gpu/src/rt.rs:1669`,
  `rt.rs:1795`; Darner `TlasSource::Heap` `darner-shader/src/emit/rayquery.rs:72-86`,
  `tlas_for_descriptor` `hwrt.rs:5867`).
- An unbuilt top level binds an empty one in both (the port source `structure()`
  `rt.rs:1186-1190`; Darner `tlas_gpu_va` `hwrt.rs:5849-5865`).
- `*-shader/src/bvh.rs` is only the node format and constants (89 lines);
  Darner's `darner-shader/src/bvh.rs` holds them too, with the CPU reference of
  the node test. Nothing to port.

## 8. Positions pool and instance arrays (track B, with A6)

The port source keeps, per bottom level, a copy of its triangles' positions in one pool
buffer (512 MiB by default, `*_RT_POSITIONS_MB`, `rt.rs:115-127`), written by
its `TRIANGLES` pass at each build (`rt.rs:3845-3916`, `write_copies`
`rt.rs:3485`), and per top level the array of section 5. Only replacement
shaders that declare `positions` read them, through root views `u254` and
`u248+k` (`rt.rs:74-80`, `SLOT_POOL` `rt.rs:138`; for example
`reference/port-source/shaders/replace/08e50a381bf0a55d.compute.views`). They exist
for track B's shaders, and the pool is a reserved buffer (`make_copies`
`rt.rs:275-298`): **A6**. Without track B the pool and the `TRIANGLES` pass
cost card time and memory for nothing, so they should land with track B, not
before.

## Summary table

| # | Item | the port source | Darner | Gain | Darner file | Task |
|---|---|---|---|---|---|---|
| 1a | Structures built in the title's own blocks; title's allocator and frees hooked | `rt.rs:1431-1592`, `bvh.rs:146-215` | own map and buffers, `hwrt.rs:3691`; budget and LRU `hwrt.rs:1128-1189` | memory and fewer rebuilds expected; speed unknown | `xboxbvh.rs`, `hwrt.rs`, `darner-game/src/lib.rs`, loader | C-new (reserved part: A6) |
| 1b | Small structures on 256 bytes in shared slabs | `rt.rs:1197-1293` | 64 KiB placed or committed each, `hwrt.rs:2543`, `hwrt.rs:2960-3064` | memory expected; speed unknown | `hwrt.rs` | C-new |
| 1c | Title's scratch used | `rt.rs:2058-2090` | told 256, own leases, `hwrt.rs:5612-5617`, `hwrt.rs:4011-4016` | small, unknown | `hwrt.rs` | C-new |
| 1d | Structure buffers outside streamed memory's range | `rt.rs:1377-1424` | not needed today | none alone | `hwrt.rs` | with 1a |
| 2a | Packed indices and quantised positions decoded on the card | `rt.rs:2897-2945`, `rt.rs:3685-3783` | CPU decode, `hwrt.rs:4721-4810`, CPU index scan `hwrt.rs:4859-4900` | CPU time and hitches expected (Darner's own past figures: `hwrt.rs:1465-1468`, `hwrt.rs:3053-3061`); not measured now | `hwrt.rs` | C-new |
| 2b | No per-build copy of plain inputs | `rt.rs:2664-2745` | `clamp_ib`/`copy_vb` at each build and refit, `hwrt.rs:4944`, `hwrt.rs:4968` | card time expected; keeps a #3706 guard, needs care | `hwrt.rs` | C-new |
| 2c | Transforms taken at the call | `rt.rs:2781-2819` | has it, `hwrt.rs:4974-5008` | none | none | none |
| 3a | Top-level updates honoured | `rt.rs:3058-3066` | always full, `hwrt.rs:5053-5056` | card time expected, unknown | `hwrt.rs` | C-new |
| 3b | Rehydrate flags | title's, `rt.rs:2146` | `PREFER_FAST_TRACE`, `hwrt.rs:5762` | unknown; read the title's flags first | `hwrt.rs` | check only |
| 4a | Real compaction, guarded by range | `rt.rs:2161-2275`, `rt.rs:3354-3416` | full size told, alias copy, `hwrt.rs:5636-5663` | memory expected; small card cost | `hwrt.rs` | C-new, after 1a |
| 5 | Smaller remap table, no LRU marks | `rt.rs:996-1040`, `rt.rs:3784-3834` | `hwrt.rs:5088-5096`, `hwrt.rs:1778-1891` | small | `hwrt.rs` | C-new, after 1a |
| 6 | One barrier pair per call | `rt.rs:3285-3317` | one per wave of 64, `hwrt.rs:4061`, `hwrt.rs:1482` | small | `hwrt.rs` | C-new, optional |
| 6' | Per-frame build budget | none | `hwrt.rs:1461-1483`, `hwrt.rs:4398` | Darner's is safer | none | keep Darner's |
| 7a | Walks found by hand table (7 programs) vs general matcher | `sites.rs:9-56`, `sites.rs:304` | `rayquery.rs:1-19` | unknown; check Darner lifts the port source's seven | none | check only |
| 7b | Invalid rays not traced | `*-shader/.../rayquery.rs:194-202` | none found, `rayquery.rs:7022-7037` | stability, not speed | `darner-shader/src/emit/rayquery.rs` | C-new |
| 8 | Positions pool and instance arrays | `rt.rs:115-138`, `rt.rs:3845-3916` | none | only with replacement shaders | `hwrt.rs` | track B (pool: A6) |

"Unknown" and "expected" mean not measured: each port should be measured
on its own with the roadmap's bench.
