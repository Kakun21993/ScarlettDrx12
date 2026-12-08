# The port source's translator changes that Darner lacks

Roadmap task C4. The port source's copy is `reference/port-source/crates/*-shader/src/` (written
`L/` below); Darner's is `crates/darner-shader/src/` (`D/`); the card side is
`crates/darner-gpu/src/` (`G/`). Every entry says what the port source does, where, which Darner file
a port would change, and what was not checked.

**How this was made:** by reading and grepping both trees, checking each "Darner lacks it"
claim by searching Darner for the same behaviour under other names, then having every item
read a second time by a different reviewer. **Nothing here was run:** no build, no test,
no game. "Not run" means a claim about how a program behaves is read from code only.

**Left out, as the task says:** the wave64 lane pairs (`emit/wave.rs`, on the rebar
branch) and the wave64 stall guard (`stall_guard_off`, task C3). `emit/made.rs` and
`emit/alike.rs` are not lane pairs but serve wave64 programs run as two host waves, so
they are listed once, in "Scope to decide".

C5 ports the `ir.rs` items, C6 the `emit/mod.rs` and `emit/shader.rs` items. The by-hash
items below (B) and the others need a task of their own; this file does not make one.

## A. `ir.rs`, `emit/mod.rs`, `emit/shader.rs`

### A1. Buffer offsets clamped below 2 GiB (`emit/shader.rs`) - the cheapest port

- **The port source:** `L/emit/shader.rs:439` `op` clamps the offset of raw and typed buffer
  accesses and atomics (opcodes 139, 140, 68, 69, 79, 78): to `0x07ff_ffff` for 68 and 69,
  to `0x7fff_ffc0` for the others (argument 2 for `atomicBinOp`, 78), lines 448-480. Its
  comment ties it to an NVIDIA MMU fault and watchdog hang seen under vkd3d-proton.
- **Darner:** `D/emit/shader.rs:445-464` `op` has no clamp, and it is the one place that
  makes a `dx.op.*` function, so a clamp at its top covers every load and store.
  Neither constant appears anywhere in `D/`.
- **Port:** `crates/darner-shader/src/emit/shader.rs` (C6). The link to native Windows
  D3D12 is not shown: the port source's comment names vkd3d-proton.

### A2. Live-quad kills (`emit/mod.rs`, with `structure.rs` and `emit/lower.rs`)

- **The port source:** after a pixel kill, killed lanes keep running as helpers of a quad that still
  has a live lane (a quad read after a kill then sees them). `L/emit/mod.rs:429`
  `translate_built` falls back to the old form with `structure::without_live_quads` if the
  new form does not translate (`FELL_BACK`, `live_quads_fell_back`, :445-466; applied at
  :500 and :543). Parts: `L/structure.rs:59` `Atom::QuadLive`, :648 `live_quad_sources`,
  :666 `without_live_quads`; `L/emit/lower.rs:957-964` (`LIVE_QUADS`, `take_live_quads`).
- **Darner:** `D/structure.rs:45` has `Atom::Quad` only; none of those names exist in `D/`.
- **Port:** `crates/darner-shader/src/emit/mod.rs` (wrapper around `translate_plain`,
  `D/emit/mod.rs:754-783`), plus `structure.rs` and `emit/lower.rs`, which C6's files do not
  include: the task that ports it has to ask for them.

### A3. Sample-mask pixel stage for depth-only pipelines (`emit/mod.rs`)

- **The port source:** `L/emit/mod.rs:349` `translate_quad_masked`, :357-397 `quad_mask_ps`;
  `L/emit/shader.rs:730-756` `kill_by_quad_mask`, `USER_QUAD_MASK = 0x109` (:192).
- **Darner:** the mask is added only to a pixel shader (`D/emit/lower.rs:1093`
  `with_pixel_mask`, :3159; `USER_PIXEL_MASK = 0x108`, `D/emit/shader.rs:170`).
  `G/pipeline.rs:594-600` `masked_pending` returns `None` without a pixel stage, and
  `G/draw.rs:2902-2906` then draws with the plain pipeline; `G/list.rs:2964-2969` says only
  draws with a pixel shader are masked. So depth- or stencil-only draws under a sample mask
  are not masked. Not run: whether the title makes such draws is not known.
- **Port:** `emit/mod.rs` and `emit/shader.rs` (C6), plus `G/pipeline.rs`.

### A4. Loop report (`emit/mod.rs`, `emit/shader.rs`)

- **The port source:** names each program whose loop ends at the iteration limit:
  `L/emit/mod.rs:170-175` `loop_report`, `L/emit/shader.rs:108-136` and :711-728,
  `L/emit/lower.rs:14347-14378`, read on the card side in
  `reference/port-source/crates/*-gpu/src/loopreport.rs`. A diagnostic only.
- **Darner:** has the limit (`D/emit/mod.rs:168` `loop_limit`, call site
  `D/emit/lower.rs:15103` `count_iteration`) and no report. The port source's slot is
  `heap_view_slot() + 1`, which Darner does not have, so a port picks a slot of its own.
- **Port:** `emit/mod.rs`, `emit/shader.rs`, `emit/lower.rs`, and a reader in `darner-gpu`.
  Related to task C9 (the program that loops to the 4,096 cap).

### A5. Read reuse over buffers the program cannot change (`emit/bitcode/opt.rs`, pass `FIXED`)

- **The port source:** `L/emit/bitcode/opt.rs:63` `FIXED`, module doc :29-35, `fixed_read` :663, use
  :741; selected by `shader_opt` (doc at `L/emit/mod.rs:189-190`).
- **Darner:** `D/emit/bitcode/opt.rs:76` is `64 = WIDE`, a different pass; `LOADS` (:63)
  works inside one block, and `LICM` (:77) moves only pure instructions, so buffer loads
  are not reused across blocks (constant-buffer loads are, :448). The gain is not known.
  Part of the port source's `FIXED` depends on its own host tables (A6).
- **Port:** `crates/darner-shader/src/emit/bitcode/opt.rs` (not on C6's list).

### A6. Descriptor tables and constants read in place (`emit/shader.rs`) - a different design, not a drop-in

- **The port source:** `SLOT_SHIFTS`, `SLOT_TABLES`, `CONSTANTS_IN_HEAP`, `BYTES_IN_HEAP`,
  `heap_view_slot`, `view_title_limit` (`L/emit/shader.rs:55-106`, :260-273;
  `L/emit/mod.rs:276-298`).
- **Darner:** solves a related problem its own way (`D/emit/shader.rs:26-50` slot strides
  and view addresses; `constants_raw`/`DARNER_PORT_CBV` and per-slot raw views, about
  :276-330), so it is partly equivalent. Slots 252 and 253 are already taken there
  (`SLOT_TABLE_STRIDES`/`SLOT_MEET`, `SLOT_FAULTS`). Darner's `VIEW_LIMIT`
  (:258-273) clamps a computed view index to the end of the heap, the port source's to the end of the
  title's slots; whether an index can reach Darner's own regions is unclear.
- **Port:** needs the card side too (`G/descriptor/host.rs`); only worth doing with A5.

### A7. 16-bit integer typed views as halves (`emit/halves.rs`, `HostShader.half_views`)

- **The port source:** `L/emit/halves.rs` (182 lines) lowers 16-bit typed buffer accesses through an
  unsigned handle and reports the places in `HostShader::half_views` (`L/emit/mod.rs:256-271`,
  filled at :1022-1023); uses at `L/emit/lower.rs:3399`, 8249, 13429, 13713, 13772. Card side:
  `*-gpu/src/halves.rs` (`twin`) and `*-gpu/src/draw.rs:4947`.
- **Darner:** no `half_views`. It covers d16 typed accesses at run time through
  `integer_view` on table views (`D/emit/lower.rs:9501-9515`, tested bit-exact for the face
  network, `D/emit/valu_tests.rs:2748-2760`), and its comment says a float handle passes the
  raw bits exactly on RTX. Not covered: a whole-dword format load read only as f16 through a
  float or signed view, and the unsigned twin on the card. The gain on NVIDIA is doubtful.
- **Port:** a new `D/emit/halves.rs`, `D/emit/lower.rs` (`buffer`, :13905-14050), a field
  in `HostShader` (`D/emit/mod.rs:2151`), and `G/draw.rs` with a new card-side file.

### A8. The stripped forms' "gone" repair (`ir.rs`)

- **The port source:** `L/ir.rs:643` `without_early_outs`, :661 `strip` (pops the branch only when
  `!gone_on()`), :703 `gone_on`, :744 `with_gone`, :753 `loops`, :791 `Way`, :814 `ways`,
  :879 `unfit`, :969 `without_skips`, :1278 `Left`, :1294 `left`. A wave with no lanes is
  sent out of loops, and `s_cbranch_execz` is kept as a mark. Switched on at
  `L/emit/mod.rs:520` only for the programs in `by_hash::STRIPPED_GONE` (B6).
- **Darner:** `D/ir.rs:747` `without_early_outs` still pops the branch at once; no `gone_on`,
  `with_gone`, `unfit`, `Left` or `ways`. Darner's own stall guard (`D/ir.rs` about 840-900,
  #1914) keeps a skip in front of a loop that could turn until the watchdog, so the
  "empty wave loops forever" part is partly covered; the "empty wave runs scalar loads on
  junk registers" part is not.
- **Port:** `crates/darner-shader/src/ir.rs` (C5). It changes the same functions as C3
  (`without_skips`, `strip`), so the two tasks must agree on who edits what.

### A9. A direct dispatch of more than 65,535 groups in x (`emit/shader.rs` and the card side)

- **The port source:** runs it in parts (`reference/port-source/crates/*-gpu/src/draw.rs:3920-3934`,
  `group_base` :6755); the shader adds the base (`L/emit/lower.rs:3639`, `USER_GROUP_BASE`).
- **Darner:** passes `Dispatch(x, y, z)` straight to the card (`G/draw.rs:5585`), above
  D3D12's 65,535 per-dimension limit; only the indirect path deals with it
  (`G/indirect.rs:288-293`). Not known: whether the title makes such direct dispatches,
  and what NVIDIA does with them.
- **Port:** `D/emit/shader.rs` (a new user-data code; `0x104` is taken in Darner),
  `D/emit/lower.rs` (the group-id add), and `G/draw.rs`.

## B. Hash-keyed rules (`emit/by_hash.rs`, `emit/by_hash/`)

Darner has no `by_hash` module (no `replace_code`, `code_key`, `rules_for`, `Rule`/`WHOLE`,
`stripped_gone`, `idle_lds_reads`). Its program-specific exceptions are keyed other ways:
container-digest lists in `D/emit/mod.rs` (`wide_by_default` :1533-1601, with 19 digests;
`known_write_only_kernel` :831-841), a code rewrite before IR in `D/emit/water_tile_append.rs`
(digest, length 2112 and FNV-1a, entered at `D/emit/mod.rs:772`), the postfx strips
(`D/emit/postfx.rs` `apply`), the loop limit list (`DARNER_SHADER_LOOP_LIMIT_OF`, empty by
default since 2026-12-07; it was `7b2c3c1db2298f44:1024`) and the lists in `G/pipeline/make.rs`. About 24 of the port source's 191 rule
hashes appear in Darner, only in those lists, tests or comments.

**Common port:** a new `D/emit/by_hash.rs` and data files, entered from `D/emit/mod.rs`
(`emit` :801, `emit_strict` :932) as the port source does at `L/emit/mod.rs:520-560` and :999; for
replaced code, hooked into `D/native.rs` `code_for_ir` (:191), as the port source does at
`*-shader/src/native.rs:175` (Darner's `patched_code`, :186, applies only the export
patches). The keys are the first 8 bytes of the BLAKE3 of the container
(`L/emit/by_hash.rs:423`) or of the DXIL part (:118). The shader cache key must take the
rules in (`rules_for`, `L/emit/by_hash.rs:449-527`; *-gpu `shader_cache.rs:121`, :446): in
Darner that is `G/shader_cache.rs:503-516`. Each row below says only what is missing.

- **B1. Replaced GFX10 code (`CODE`, `by_hash/code.rs`, 22 rows keyed on length and FNV-1a).**
  Missing in Darner:
  - `PS_VoxelizeVisiblity` (`405bfb31f54125ae`, rows `code.rs:286-541`); Darner likely refuses
    it with "an opaque lane mask" (`D/emit/lower.rs:4925`, :4936). Not run.
  - `TV_Tiled_LocalLights`, second row (`0x3030..0x3044`, `code.rs:600-630`, not on every
    host): Darner folds `5dc3b25986622949` and `6f225b641c5b0708` on 32-lane hosts (one host
    wave a console wave, so the first-lane read at 0x3040 is the console's) and runs them by
    default (`DARNER_WATER_LIGHT=0` leaves them out); this row is for the unfolded form only.
  - `VS_WaterResolveTiled_Variant` (`24abbd85477b8da6`, length 704, `code.rs:709-754`);
    whether Darner's VCC rebuild gets the same driver result needs a capture.
- **B2. Unread edges for three programs (`TABLE`, `by_hash/rules.rs`, 11 rows):**
  `CS_RaytracingResolve_ae7b7f3c_Wrapped` and `_b1139868_Wrapped` (9 keys) and
  `CS_PrescalarizeLightLoop_68be7063_Wrapped` (1). Darner has no `live_edges`
  (`L/emit/lower.rs:14437`, used :14520, :14586) and no per-program Unread; its `io::Target::Unread`
  is a vertex export and `keep_old.rs:214` is a different test. Port into the phi filling,
  `D/emit/lower.rs` (about :15270-15380).
- **B3. `EXCHANGED_ADDS`, `CS_BeginUpdate` (`7f61193d2c0e5f22`).** NVIDIA native Windows
  refuses `ds_add_rtn_u32` of a negated value (0x6a8-0x6ac) as `atomicrmw add`
  (`0x8007000E`); the port source uses a compare-exchange (`L/emit/lower.rs:6952`, :6972). Darner always
  emits `atomicrmw add` (`D/emit/lower.rs:6945-6946`, :6999-7001) and already uses a
  compare-exchange loop for `ds_sub_u32` for the same refusal (`D/emit/lower/memory.rs:6-12`,
  whose doc names "an atomic addition of the negated data too"). The one NVIDIA-specific item
  in this section. Port: one arm in `lower.rs` and a cmpxchg add beside `lds_sub`.
- **B4. `ALIKE`, `HALF_WAVE_LDS`, `BATCHED_LANE_READS`**, all for the irradiance-cache SH
  programs (`0a5d4f9047b3dce4` `IntegrateIrradianceSH`, `a53a7977fe762268` `_Shade`,
  `be14e72d86362031` `_ShadeSecondary`; `L/emit/by_hash.rs:270-280`): the batched-reads rule
  turns 27 `v_readlane_b32` (0x2878-0x2a3c) into 2 barriers instead of 54. Darner widens
  `IntegrateIrradianceSH` (`D/emit/mod.rs:1568-1576`, `safe_single_wave` :1117); it has none
  of the three rules, and `DARNER_LDS_BATCH` (`D/emit/lower/lds_batch.rs`, off) is related
  but narrower. Whether Darner's result is exact: not run. These are also wave64 work (see
  "Scope to decide").
- **B5. `OWN_BARRIERS`** (`CS_CollectTriangles_Meshlets` `6b82bc7d22016cb5` and
  `CS_CollectTriangles` `6832a9da15c2e584` to 8187; two decal-trail programs
  `1d434307d981352a`, `3b02415f67c6b0d8` to 5123; `L/emit/by_hash/own_barriers.rs`, used
  `L/emit/lower.rs:1283`, :2452-2583). Darner fits the meshlet program's 32 KiB only in the
  folded form by dropping the wave counter (`D/emit/lower.rs:1707-1712`, :2701), with no
  per-program rule.
- **B6. `STRIPPED_GONE`** (51 hashes: 12 `CS_ShadowRenderTiled*`, `5dc3b25986622949`, the
  two `CS_Tree_BatchCull*`, and others; `L/emit/by_hash/stripped_gone.rs`). The list that
  switches A8 on; Darner widens some of these by digest (`D/emit/mod.rs:1556-1567`).
- **B7. `WHOLE`: a form chosen per program** (`L/emit/by_hash/whole.rs`; the port source's `Rule`,
  `L/emit/by_hash.rs:187-243`). Darner picks the form on a ladder (`D/emit/mod.rs`
  `emit_strict` :932-1400) with digest lists, and its digests are DXBC header checksums
  (`D/emit/mod.rs:3309`), so the port source's hashes cannot be matched to them statically. Several
  programs are already handled another way (`TV_GenerateTiles` by the water-tile rewrite,
  `CS_GenerateShaderBinOffsets` by `safe_single_wave`).
- **B8. Ray-query sites** (`emit/sites.rs`, 3109 lines, and `sites/table.rs`, 7 programs).
  Not a gap but a different design: Darner's `D/emit/rayquery.rs` (`DARNER_HW_RT=1`) is a
  general matcher with its own table layout (`SLOT_TLAS_BASE`, :983-1020). Which of the 7
  programs Darner refuses: unclear, not run. It belongs with task C10.

## Scope to decide

`emit/made.rs` (609 lines; `L/emit/lower.rs:2682`, :9743, :9780) and `emit/alike.rs` (423
lines; `L/emit/lower.rs:938`, :2508, only for `by_hash::ALIKE`) exist for a wave64 program
run as two host waves of 32. Darner has neither (nearest: `lane_uniform`,
`D/emit/lower/analysis.rs:500`, which is narrower). They are not in `emit/wave.rs`, so the
exclusion in C4's row may or may not cover them: staff decide.

## Checked, and not a gap

- `emit/own_bits.rs`: Darner's copy is a superset (`why` flag, `DARNER_WAVE_OWN_BITS`, tests).
- `emit/counted.rs`: Darner has it as `D/emit/lower/trips.rs` (`constant_trip`), with a pass
  ceiling of `1 << 16` against the port source's `1 << 20`, and it does not follow plain `s_mov`
  copies. A small difference, not listed as a task.
- The measured-descriptors retry (`ONLY_DATA`, `with_measured_descriptors`,
  `L/emit/lower.rs:2076-2094`): Darner already types such a descriptor from its dwords
  without a retry (`D/emit/descriptor_data.rs:23` `sized_view`, :508 `unused_descriptor_kind`),
  and is stricter (it refuses when the layers or depth dword is read).
- `IDLE_LDS_READS` (22 programs): Darner holds every LDS access to the program's size by
  default (`D/emit/lower/analysis.rs:232-238`, `DARNER_LDS_BOUNDS=0` turns it off), so idle
  lanes' reads are covered; the 25 `FACE_PROGRAMS` it exempts include none of the 22.
- `COUNTED_VIEWS`, `CHOSEN_SAMPLERS`, `ORDERED_VIEWS`, and the `swizzle_exec` rule: Darner
  does each for every program (`D/emit/descriptor_data.rs` `sized_view`; `D/emit/lower.rs`
  `sampler_phi_choice` :9386-9480; ordered sections :13004-13010 with `pops_collision`
  :3016-3070; `ds_swizzle_b32` :6565). Not run on those programs.
- Replaced code for `CS_DefragHeap_ComputeRelocations`, `PS_PedTexturedCutOutTint_Zero`,
  `CS_TV_Tiled` and `TV_Tiled_LocalLights` (first rows), `CS_TransmissionVolumetrics` and
  `CalcChunkOffsets`: Darner covers each in general (a wide form with host-wave meetings;
  `pops_collision`; `first_thread_init`, `D/emit/lower.rs:6434-6460`; the indirect clamp pass
  writing mesh records as `(x, 1, 1)`, `G/indirect.rs:135-141`). `CalcChunkOffsets` matters
  again if `DARNER_INDIRECT_DIRECT` becomes the default.
- `psv_interps`, `EARLY_DEPTH`, the pixel mask: present in Darner.
