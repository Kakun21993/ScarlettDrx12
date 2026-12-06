# larp ports in Darner

larp v1.1.0 is a GPL-3.0-or-later fork of Darner. Its source is kept read-only in
`reference/larp/` (see `reference/README.md`): it is never built or run. This page
lists the parts that have landed in Darner. Every Darner switch here is off by
default unless the table says otherwise. ROADMAP task S3 keeps this page current.

In the table, "larp source" paths are under `reference/larp/`, and "Darner file(s)" paths are
Darner's own. "Rebar" is what the ROADMAP's **Frozen** section says staff's `rebar` branch does
with the port. The branch is not public, so where the ROADMAP says nothing, the cell says so.

| Switch | What it does (one line) | larp source | Darner file(s) | Default / values | Known problems | Rebar |
|---|---|---|---|---|---|---|
| `DARNER_HEAP_FEED` | A submission's long send runs go into the card's copies on a copy queue of their own, not as copies on the drawing queue. | `crates/larp-gpu/src/heapfeed.rs`, with `Host::copy_send` and `Host::behind_copies` in `crates/larp-gpu/src/host.rs`. Always on in larp (no switch found). | `crates/darner-gpu/src/host/heapfeed.rs`, `host.rs`, `host/send.rs` | Off. `1` turns it on (`heapfeed.rs:38`). | None recorded. Only the transport is ported (note 1). | Removed: rebar deletes `host/heapfeed.rs` and adds `heap_announce.rs` (`DARNER_HEAP_ANNOUNCE`) (A1). |
| `DARNER_TEXHEAP` | Host textures that would each be a committed resource are placed in 64 MiB heaps of D3D12 Memory Allocator. | `crates/larp-gpu/src/texheap.rs`, `crates/larp-gpu/d3d12ma/shim.cpp`. Always on in larp (no switch found). | `crates/darner-gpu/src/texheap.rs`, `crates/darner-gpu/d3d12ma/`, `build.rs`, `resource.rs` | Off. Any value but `0` turns it on (`texheap.rs:57`, `switch.rs:14`). | None recorded. | Removed: rebar deletes `texheap.rs` and `d3d12ma/`, and brings `poolheap.rs` and `rebar_pool.rs` (A8). |
| `DARNER_ALIAS_ON_CARD` | Views mapped inside the title's alias pool are left uncommitted; a page that is touched is committed by a fault handler. | `crates/larp-gpu/src/regions.rs` and `crates/larp-hle/src/modules/xmem.rs` (the alias pool). Always on in larp (no switch found). | `crates/darner-gpu/src/alias_pool.rs`, `watch.rs`, `crates/darner-hle/src/modules/xmem.rs` | Off. `1` turns it on (`alias_pool.rs:51`). | None recorded. | Removed: rebar deletes `alias_pool.rs` and turns on `DARNER_POOL_OWNED` (A10). |
| `DARNER_TEX_DISCARD` | Title pages that hold only a final streamed texture's file bytes are given back to Windows, and made again from the same DirectStorage requests before any read. | `crates/larp-gpu/src/streamed.rs` (`give_up`). Always on in larp (no switch found). | `crates/darner-gpu/src/texdiscard.rs`, `texture.rs`, `crates/darner-hle/src/modules/xmem/texgive.rs`, `modules/dstorage.rs` | Off. `1` turns it on (`texdiscard.rs:48`). | Cases not covered, listed in `texdiscard.rs:34-39` (note 2). | Removed: rebar deletes `texdiscard.rs` (A12). |
| `DARNER_WC_ON_DEMAND` | The title's write-combined heap is only reserved; pages are committed as its allocator hands them out and given back when freed. | `crates/larp-gpu/src/wcdemand.rs`, hooks in `apps/larp/src/hooks.rs`. Always on in larp (no switch found). | `crates/darner-hle/src/wcdemand.rs`, `modules/xmem.rs`, `apps/darner/src/run.rs` | Off. `1` turns it on (`wcdemand.rs:63`). | None recorded. Known build only: otherwise the heap is committed whole (`run.rs:972`). | Removed: rebar deletes `crates/darner-hle/src/wcdemand.rs` (A12). |
| `DARNER_DSTORAGE_CACHE` | Decoded BCPack results are kept on disk (`cache\dstorage`) across runs; the same request again is a read and a copy. | `crates/larp-hle/src/modules/dstorage/store.rs`. Always on in larp (`apps/larp/src/run.rs:38`). | `crates/darner-hle/src/modules/dstorage/store.rs`, `modules/dstorage.rs`, `apps/darner/src/run.rs` | Off. `1` turns it on (`store.rs:46`). `DARNER_DSTORAGE_CACHE_GB` caps it (32 GB); `DARNER_DSTORAGE_CACHE_CHECK=1` decodes each hit again to compare. | None recorded. | Removed: rebar deletes `dstorage/store.rs` (A12). |
| `DARNER_TABLEFILL` | The title's two descriptor table fills are hooked, so a draw skips table entries already known to be up to date as a group. | `crates/larp-gpu/src/tablefill.rs` (the transient half), `apps/larp/src/hooks.rs` (`descriptor_tables`). Always on in larp (`apps/larp/src/run.rs:220`). | `crates/darner-gpu/src/tablefill.rs`, `crates/darner-hle/src/tablefill.rs`, `draw.rs`, `list/thin.rs`, `apps/darner/src/run.rs` | Off. `1` turns it on (`darner-gpu` `tablefill.rs:39`). Needs `DARNER_TABLE_SAME` on (note 3). | None recorded. Marked experimental (`run.rs:1033`); known build only (`run.rs:1041`). | Removed: rebar deletes `tablefill.rs` (D6b; note 3). |
| `DARNER_INDIRECT_DIRECT` | Indirect draws and dispatches read the title's record directly, with no clamp pass, except a listed set of programs. | `crates/larp-gpu/src/indirect.rs` (`bounded`, `OVER`). larp's default (no switch found). | `crates/darner-gpu/src/indirect/direct.rs`, `draw.rs` | Off. `1`, `2` or `3` (`direct.rs:61-67`, note 4). | Nothing bounds a direct record: one its writer did not fill can run until the display driver is reset (`direct.rs:35-39`). | Removed: rebar deletes `indirect/direct.rs` (D6b). |
| `DARNER_SHARED_ALLOCATORS` | The host lists a thread records in one frame share command allocators; landed lists are reset on a thread of their own. | `crates/larp-gpu/src/allocators.rs`. Always on in larp (no switch found). | `crates/darner-gpu/src/allocators.rs`, `host.rs`, `list.rs` | Off. `1` turns it on (`allocators.rs:43`). | None recorded. | Removed: rebar deletes `allocators.rs` (D6b). |
| `DARNER_LIST_REUSE` | A host list's tables keep up to 256 KiB of room each over a reset. | `crates/larp-gpu/src/host.rs` (`Reuse`, `KEEP_BYTES`, lines 3550-3563). Always on in larp (note 5). | `crates/darner-gpu/src/host.rs` (`list_reuse`, lines 5934-5956) | Off. `1` turns it on (`host.rs:5941`). | None recorded. Not measured yet: task D6a. | Not stated (rebar not public). D6a, not frozen, measures it and turns it on or removes it. |
| `DARNER_RECORD_THREADS` | The title records its render phases on 6 to 8 threads instead of its own 5. | `apps/larp/src/subrender.rs`. On in larp: 8 threads unless `LARP_SUBRENDER_WORKERS` says otherwise (`subrender.rs:622-627`). | `apps/darner/src/subrender.rs`, `crates/darner-game/src/subrender.rs`, `crates/darner-loader/src/subthreads/mod.rs`, `apps/darner/src/run.rs` | Off (unset, empty or `5`). `6`, `7` or `8` (`subrender.rs:635-647`). | None recorded. With it on, the title's async compute is turned off (`subrender.rs:41-44`); known build only (`subrender.rs:658-660`). | Replaced: rebar brings `DARNER_RECORDING_THREADS` (larp's subrender) (D6c). |
| `DARNER_COMPUTE_QUEUE` | Plain submissions of the title's compute queues run on a second direct queue, beside the first queue's earlier work. | `crates/larp-gpu/src/queues.rs`. On in larp: two host queues unless `LARP_ONE_QUEUE=1` (`queues.rs:87-102`). | `crates/darner-gpu/src/host/compute_queue.rs`, `host.rs` | Off. `1` turns it on (`compute_queue.rs:68`). | None recorded. A cut-down port (note 6). | Removed: rebar deletes `host/compute_queue.rs` (D6b). |
| `DARNER_STREAM_BUDGET_MB` | The title's stream pool and its category budgets are lowered to the given size at the pager's start. | `--stream-budget` and the menu's stream budget (`crates/larp-hle/src/settings/extra.rs:71-76`), passed to `crates/larp-gpu/src/pager.rs` (`install`, line 162). Off in larp unless chosen. | `crates/darner-hle/src/pager.rs` (lines 920-990), `apps/darner/src/run.rs` | Off (unset or `0`). A size in MB; only lowers (`pager.rs:940`). | Not applied when `DARNER_STREAM_ARENA=1` (`run.rs:900`); known build only (`run.rs:902`). | Removed with the file: rebar deletes `crates/darner-hle/src/pager.rs` and brings `crates/darner-gpu/src/pager.rs` and `apps/darner/src/stream_pager.rs` (A9). |
| `DARNER_STREAM_ARENA` | The title's streaming pager is replaced by an arena of ours, committed as it is handed out, in place of its physical pool. | `crates/larp-gpu/src/pager.rs`, `apps/larp/src/hooks.rs` (`stream_pager`). Always on in larp (`apps/larp/src/run.rs:213`). | `crates/darner-hle/src/pager.rs`, `apps/darner/src/run.rs` | Off. `1` turns it on (`pager.rs:68`). | Work in progress: commit d17debbc4 says it "crashes without the texture port"; marked experimental (`run.rs:894`). | Removed with the file, as `DARNER_STREAM_BUDGET_MB` (A9). |
| `DARNER_PIPELINE_RELEASE` | A graphics pipeline made ahead that no draw has asked for is let go once made; a draw that needs it later loads it from the pipeline library. | `crates/larp-gpu/src/pipeline/make.rs` (`Pending::make`, lines 174-190). Always on in larp (no switch found). | `crates/darner-gpu/src/pipeline/make.rs` (lines 493-511) | **On.** `0` turns it off (`make.rs:509-510`). | The doc comment still ends "Off by default until measured" (`make.rs:503`); the code is on (note 7). | Not stated (rebar not public). |
| `DARNER_RELEASE_HELD` | A submission or queue wait can leave held work to the thread already releasing it. | `crates/larp-gpu/src/queue.rs` and `perf_flags.rs` (`LARP_OPT_RELEASE_HELD`, on by default in larp). | `crates/darner-gpu/src/queue.rs` | Off. `1` enables the try-lock path. | The queue's `behind` line handles its own work. Fences, presents and forced passes still wait (note 8). | Not stated. D2b covers a possible default change. |
| `DARNER_SHADER_REPLACE` | Loads replacement DXIL by program hash and stage while keeping the translated shader's binding interface. | `crates/larp-gpu/src/shader_replace.rs`. Larp can find a default replacement folder. | `crates/darner-gpu/src/pipeline/replace.rs`, `pipeline.rs` | Off when unset, empty or `0`. A folder path enables it. | Programs needing `.views` or `.interface` sidecars use the original translation when available (note 9). | Not stated. |
| `DARNER_KEYBOARD_DRIVING` | In the driver's seat, the native mouse path adds a configurable handbrake key and maps Shift and Ctrl to lean. | `crates/larp-hle/src/vehicle.rs` and `modules/gameinput/mouse.rs` (`LARP_KEYBOARD_DRIVING=1`, opt-in). | `crates/darner-hle/src/modules/mnk.rs`, `modules/mnk/vehicle.rs`, `modules/gameinput.rs` | Off. `1` enables the driver bindings. `DriverHandbrake` in `bindings.ini` defaults to Space. | The port is scoped to the native mouse path and the driver seat. | Not stated. |

## Notes

1. **Heap feed.** larp feeds the title's whole graphics heap to one buffer on the card, from
   hooks that say which ranges the title wrote. Darner's port takes only the transport: the
   ranges are Darner's own dirty ranges, and the copy queue first waits for the drawing queue
   ([heapfeed.rs:5-27](../crates/darner-gpu/src/host/heapfeed.rs#L5)). It takes precedence over
   `DARNER_UPLOAD_QUEUE` when both are on (commit faa631a0b).
2. **Texture discard, not covered** ([texdiscard.rs:34-39](../crates/darner-gpu/src/texdiscard.rs#L34)):
   pages the title's own code reads after the texture is placed; a given-up page the title
   writes with its CPU while a texture over it is alive (the restore would put the file's
   bytes back over it); a given-up page mapped at a new title address later; and Wine, whose
   shared mappings keep their pages. The switch is read at `texdiscard.rs:48`, and the feature
   also needs the runtime's half (`texdiscard.rs:59-61`).
3. **Table fills.** The skip uses `DARNER_TABLE_SAME`'s cache
   ([tablefill.rs:21-22](../crates/darner-gpu/src/tablefill.rs#L21)); play mode turns
   `DARNER_TABLE_SAME` on ([play.rs:225](../apps/darner/src/play.rs#L225)). Only the transient
   tables are ported; the persistent tables go the old way. ROADMAP row D6b names
   `tablefill.rs` without saying whether that is `crates/darner-gpu/src/tablefill.rs`,
   `crates/darner-hle/src/tablefill.rs`, or both.
4. **Indirect modes** ([direct.rs:24-34](../crates/darner-gpu/src/indirect/direct.rs#L24)):
   `1` as larp, no wait of ours; `2` as 1, plus the clamp's wait before each direct execution
   when something was written since the last full wait; `3` as 1, but mesh dispatches stay
   clamped. Any other value is off. Dispatches of the programs that can pass 65,535 groups in
   x, and records or counts that are not 4-byte aligned, stay clamped in every mode.
5. **List reuse in larp.** larp's `Reuse` (keep a table's room up to `KEEP_BYTES` over a reset)
   has no switch. larp's `LARP_OPT_LIST_REUSE` (`crates/larp-gpu/src/perf_flags.rs:36-39`, on
   unless `0`) is a different thing: the command list reset and recycle path
   (`crates/larp-gpu/src/host.rs:10152`, `crates/larp-gpu/src/list.rs:329`).
6. **Compute queue.** larp runs the title's compute work on a host compute queue. Darner uses a
   second *direct* queue, and the first queue waits for each submission on it before it
   signals the one host fence, so only work sent *before* a compute submission can overlap it
   ([compute_queue.rs:1-22](../crates/darner-gpu/src/host/compute_queue.rs#L1)). Open pull
   request #530 (`DARNER_ASYNC_QUEUE`) works on the same question.
7. **Pipeline release.** Turned on by default in commit d17debbc4. The comment records the
   owner's call of 2026-12-05 and an A/B with no RAM change (28.4 against 29.2 GB committed,
   [make.rs:493-495](../crates/darner-gpu/src/pipeline/make.rs#L493)). Compute pipelines are
   always kept.

8. **Held queue work.** Darner ports the try-lock and the unforced recheck in
   [`queue.rs`](../crates/darner-gpu/src/queue.rs#L372). Larp's switch also
   covers a bounded COM reaper. The try-lock in Darner applies to the path
   outside the `behind` line, which wakes its own queue worker.
9. **Replacement shader cache.** B1a keeps the original translation in the
   shader cache. Pipeline library names already hash the final code, which
   is why the ROADMAP marked B2 unnecessary. Binding sidecars and an
   interface for programs the translator refuses belong to B1b.

## F1 menu

[F6a (#723)](https://git.gtahub.st/TrustNo1/Darner/pulls/723) brings the
text-fit and value-list behaviour from
[larp's menu rendering](../reference/larp/crates/larp-hle/src/settings/look.rs).
Darner's [F1 menu](../crates/darner-gpu/src/host/menu.rs) shortens text that
doesn't fit and lists the possible values near the current setting.

## Where each port came from

The original set landed in the maintainer's ports of 2026-12-05. The later entries link their PRs.

| Switch | Commit |
|---|---|
| `DARNER_HEAP_FEED` | faa631a0b |
| `DARNER_TEXHEAP` | ea947e133 |
| `DARNER_ALIAS_ON_CARD` | 290430956 |
| `DARNER_TEX_DISCARD` | 2b239cc77, then f6d87e70a (the prelude upload path) |
| `DARNER_WC_ON_DEMAND` | 247215f80 |
| `DARNER_DSTORAGE_CACHE` | e93a8dbcc |
| `DARNER_TABLEFILL` | 2f22e4111 |
| `DARNER_INDIRECT_DIRECT` | b43f04d4b |
| `DARNER_SHARED_ALLOCATORS`, `DARNER_LIST_REUSE` | 9d7347c98 |
| `DARNER_RECORD_THREADS` | 3fa26046a |
| `DARNER_COMPUTE_QUEUE` | ace6ee425 |
| `DARNER_STREAM_BUDGET_MB`, `DARNER_STREAM_ARENA`, `DARNER_PIPELINE_RELEASE` | d17debbc4 |
| `DARNER_RELEASE_HELD` | [b8cb69d70 (#740)](https://git.gtahub.st/TrustNo1/Darner/pulls/740) |
| `DARNER_SHADER_REPLACE` | [e76f1894d (#745)](https://git.gtahub.st/TrustNo1/Darner/pulls/745) |
| `DARNER_KEYBOARD_DRIVING` | [6bed6e7f2 (#750)](https://git.gtahub.st/TrustNo1/Darner/pulls/750) |

The initial comparison used `git grep -n <switch>` and `git log -S<switch>` at
`33ff92cc4`, the matching larp v1.1.0 files and the ROADMAP's Frozen section.
S3 checked the new entries against `main` at `8f2b058` and their merge PRs.
The notes describe behaviour documented in code, commits or review.
