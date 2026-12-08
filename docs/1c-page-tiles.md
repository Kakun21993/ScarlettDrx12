# 1c: one card copy per physical page for the card-facing window

**Parked (2026-12-06).** The copies this design was for are removed by two of CNF-Larp's rules instead: the alias pool owned by the card and streamed chunks final from placement to release (`docs/roadmap-plan.md`, tracks A1 and A2). The pager replacement (`darner-gpu/src/pager.rs`, ported and not wired) moves to track D2, native streamed memory. The design below is kept in case large copies remain.

## Why
The game shows its physical pages in two windows: one the CPU uses, one the card uses (`page_backing::CPU_BASE`, `page_backing::BASE`). Darner keeps a card copy per buffer and texture in the card-facing window. Measured with `DARNER_PAGE_NOTES=check` (standstill), per frame:
- about 13 MB of buffer copies;
- of it about 5 MB are card writes landed from one copy and uploaded again into another copy of the same physical pages;
- about 5 MB are game writes that left the bytes unchanged;
- under 1 MB is new data from the CPU.

The existing write notes (guard faults, DirectStorage, our writes, remaps, landings) miss under 0.1 MB a frame, all on pages that were opened by a guard fault and written again before being guarded.

With one card copy per physical page, every view of a page is the same card memory: a card write is at once in every view, and only pages the CPU wrote need uploading.

## Reference: CNF-Larp
- `larp-gpu/src/pager.rs`: replaces the game's streaming pager; the two windows become one plain arena (no aliasing on the CPU side).
- `streamed.rs`, `finals.rs`: a streamed chunk is final from its placement (`xmem_pager_writeback_ranges_if_unaliased_q`) to its release (`xmem_stream_free_single_chunk_q`, `xmem_resource_map_release_q`); its bytes go to the card once. Our hook table has these entries (`darner-game/src/hooks.rs`).
- `heapfeed.rs`: CPU writes go to the card at announced points; card writes stay on the card.

Darner keeps the console's two-window model and does on the card what the console's MMU does: the card-facing window is tile-mapped onto per-physical-page card memory. Larp's placement and release events become an exact source of "page written" and "page gone" for the tiles (stage 6).

## Design
- **Page store.** Card memory in DEFAULT heap chunks; one 64 KiB tile per physical page, allocated on first need, keyed by the physical page (section generation, offset: `inplace::physical_pages`). Freed when the physical page is freed, after the card is done with it. `alias_rt.rs` (`ensure_chunks`, `OwnerTable`) is the precedent.
- **Windows.** Reserved buffers of 4 GiB over the card-facing window, overlapping by 2 GiB (a buffer under 2 GiB never straddles), with tile mappings onto the page store. The game's copy-map of a page becomes a tile mapping; batched, issued on the submitting queue before the next `ExecuteCommandLists` (as `pagebuf` does, host.rs `pages_map`).
- **Keeping tiles current.** A tile holds the CPU side's bytes as of the last upload, plus the card's writes since. A page noted by a CPU source (guard, ours, kernel, DirectStorage, remap-new) is uploaded before the next submission, from an upload ring by a copy into the chunk's placed buffer. A page opened by a guard fault counts as written until it is guarded again.
- **Users** (later stages): buffers and windows in the card-facing window placed in the windows (a fourth backing); textures detiled by the card from the windows; shaders reading by address through the windows.
- **Card writes back to the CPU.** The game's CPU reads its pages through the CPU window, so card writes must still land. Landing compares fetched bytes with the CPU side as last sent: for a page not noted by the CPU since its upload, the CPU side itself is that reference; a page the CPU wrote meanwhile needs a snapshot taken when the guard fault opens it (only pages with card writes pending).

## Stages (each behind `DARNER_PAGE_TILES`, off by default)
1. **Store, windows, mappings, uploads; nothing reads them.** Counters: tiles, MB uploaded a frame by source, mappings a frame, calls, card memory used. A cap on card memory for this stage.
2. **Compare.** After a card-facing shadow's refresh, a card compare of the shadow's range against the window's same addresses; mismatching pieces counted. Landings are uploaded to the tiles as well in this stage, so both should match.
3. **Buffers placed** (fourth backing): the copies' refresh disappears; landing as above; guards re-armed by the page store.
4. **Textures** detiled from the windows when a page under them changed.
5. **Shaders by address** through the windows.
6. **Larp's pager events** as exact page-written / page-gone sources; streamed chunks need no guards.

## Ordering rules
- Mappings and uploads for a submission go on its queue before its lists. Another queue that reads the window waits for that queue's fence (stage 3 on).
- A tile is freed or remapped only after every list that may read the old mapping has finished (the flight's fence).
- An upload into a tile with card writes still in flight waits for them to land first, as copies do today (settle).
