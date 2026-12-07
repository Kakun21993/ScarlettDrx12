# Table buffers: row layouts (`DARNER_TABLE_BUFFERS=rows`, `shader`)

Card tables from which a translated shader resolves a buffer shader view of a
descriptor table without a host view. Kept by
`crates/darner-gpu/src/table_buffers/rows.rs` (which also carries this text);
read by shaders with `DARNER_TABLE_BUFFERS=shader` (section "Shader" below).
Words are little-endian `u32`.

## Fixed host view slots

`N` is the null slot every view index is clamped to
(`darner_shader::emit::view_heap_limit`). With the switch on, every host view
heap reserves 115 slots below it (the title's and the dynamic slots are sized
against `N - 115`); all are raw views (`R32_TYPELESS`):

| Slot | View slot (row w1 bits 0-7) | View |
|---|---|---|
| `N - 115 + v`, `v` < 48 | `64 + v` | pool view `v`: pool place `p = v / 12`, window `k = v % 12` (a null view while no pool is there) |
| `N - 67 + s`, `s` < 64 | `s` | piece view `s`: slot `s` of the pieces' range (a null view while no buffer is there) |
| `N - 3` | `112` | the heap twin (the title's graphics heap after its first parts), whole, at most 2^29 bytes: the records' twin, and the view of buffer views over the heap |
| `N - 2` | | the entry rows buffer |
| `N - 1` | | the shape rows buffer |

Piece view `s` is the large buffer of slot `s` whole (2^28 bytes), or, for a
buffer of its own over slots `f..`, that buffer from byte `(s - f) * 2^28` to
its end (at most 2^29 bytes).

Pool view `12p + k` is the whole buffer of the ReBAR pool at place `p`
(`crate::rebar_pool`, `DARNER_REBAR_POOLS=1`) from byte `k * 2^28` to the
pool's end, at most 2^29 bytes. A raw view reaches 2^29 bytes at most, so a
pool (up to 3 GiB; the title's is 2.2 GB) has one view per 2^28 bytes, as the
pieces do: any bytes of up to 2^28 that begin in window `k` lie in view `k`.

## Entry rows buffer

A 96-byte header, then 2^21 rows of 16 bytes: row `i` (index `i` of the table
of views) at byte `96 + 16 * i`. An index past them has no row (host path).

| Header word | |
|---|---|
| w0 | `"tbr2"` |
| w1 | rows: 2^21 |
| w2, w3 | first address of the pieces' range (low, high; 0: none) |
| w4, w5 | title address the heap twin starts at (low, high) |
| w6 | the twin's bytes (0: no twin) |
| w7 | piece views: 64 |
| w8 + 4p, w9 + 4p | pool place `p` (< 4): the pool's first title address (low, high) |
| w10 + 4p | its bytes (0: no pool at this place) |
| w11 + 4p | its first view slot: `64 + 12p` |

## Shape rows buffer

2^22 rows of 16 bytes: row `n` (a placed record's shape number) at byte `16 * n`.

## A row (both buffers)

| Word | Bits | |
|---|---|---|
| w0 | 0-29 | generation (entry rows; 0 in shape rows and rows never written) |
| w0 | 30-31 | mode: 0 HOST, 1 DIRECT |
| w1 | 0-7 | DIRECT entry row: view slot (below 64 a piece view, 64-111 a pool view, 112 the heap twin's view); shape row: 0; HOST: reason (0 never written, 1 not a buffer SRV, 2 typed or whole, 3 not in one piece, 4 window-backed, 5 released, 6 no view, 7 across a pool's end) |
| w1 | 8-19 | stride (structured; else 0) |
| w1 | 20-31 | format code: 0 raw, 0xfff structured, else the host's typed DXGI format |
| w2 | | DIRECT entry row: first byte's offset in the view; DIRECT shape row: bytes added to the record's address; HOST: 0 |
| w3 | | DIRECT: length in bytes; HOST: 0 |

Only raw and structured buffer shader views are DIRECT; typed stays HOST. An
entry row is DIRECT on a piece when its bytes lie wholly in one live piece,
and on a pool when they lie wholly in one live pool (any title buffer object
or window there: the pool holds the title's own bytes where the card reads
them, never moved while it lives). A pool that is freed has its views nulled,
its header place cleared and its entry rows turned HOST before the next
submission. Outside the pieces and the pools, an entry row is DIRECT on the
heap twin (view slot 112, offset `at - w4`) when its bytes lie wholly in the
twin as its view shows it (`[w4, w4 + min(w6, 2^29))`, below 4 GiB): the
title's graphics heap, mostly constants of the transient pool read as buffers.
The twin lives as long as the process; its chunks are marked read by the card
when the row is decided, so that the sync before each submission keeps them.

The twin's bytes are the host path's: a buffer the host path makes for such a
view is placed in the twin itself (`heap_twin::place`) and is not refreshed at
a bind, so both read the twin as the sync before the submission left it, and a
draw recorded earlier in a submission reads the same bytes either way (the
twin's first assumption: the title does not rewrite bytes a submitted list
still reads). Only a placement the twin refused gives the host path a copy
refreshed at the bind; the self-check counts such views ("the host path reading
another copy").

## Resolving a record `[tag, w1, w2]`

- Kind 0 (entry `i` = w1, generation = w2): DIRECT if row `i`'s mode is DIRECT
  and its generation equals w2 (bits 0-29). Bytes `[w2, w2 + w3)` of view
  `w1 & 0xff` of the row.
- Kind 2 (placed: payload = `(w2 & 0x3fffffff) << 32 | w1`; shape `n` = payload
  bits 40-61, address `a` = bits 0-39): DIRECT only if shape row `n` is
  DIRECT. Let `t = a + row.w2`, `L = row.w3`. By arithmetic alone, the pools
  first:
  - If a header place `p` has bytes `B` > 0, base `P` and `P <= t < P + B`:
    with `d = t - P`, `k = d >> 28`, `o = d & (2^28 - 1)`, DIRECT if
    `d + L <= B` and `o + L <= min(2^29, B - k * 2^28)`: view slot
    `first_p + k`, offset `o`, `L` bytes. Otherwise the host path.
  - Else if w5 = 0, `t < 2^32` and `w4 <= t < w4 + R` (`R = min(w6, 2^29)`):
    with `d = t - w4`, DIRECT if `d + L <= R`: view slot 112, offset `d`, `L`
    bytes. Otherwise the host path.
  - Else `d = t - base` (base: header w2-w3) below `64 * 2^28`: slot
    `d >> 28`, offset `d & (2^28 - 1)`, `L` bytes.
- Anything else: the host path.

## Shader (`DARNER_TABLE_BUFFERS=shader`)

Translated shaders read the rows (`crates/darner-shader/src/emit/lower/tablebuf.rs`).
Only a load of a buffer shader view through a descriptor table at an entry the
code names (a constant offset from the table, on 32 bytes) is resolved; typed
views, unordered access, byte and 16-bit loads, constant buffers and entries the
code computes per lane read the host's view as without the setting. What a
shader reads, in order:

1. At program entry, once per table parameter (root parameter `slot`): the
   user-data dword `USER_TABLE_INDEX` (`0x109`) of that slot, the title address
   of the table's first record over 32 (`u32::MAX`: not known). Known, the
   header words w2-w6 and w8-w23 from the entry rows (`N - 2`); not known, the
   same bytes of the null slot `N` (zeros: nothing resolves).
2. Once per table parameter and entry `k`: the record `index + k`, known only
   if `index < 2^27 - k`. Its title address `a = (index + k) * 32`; it lies in
   the twin when w5 = 0 and `a - w4 < w6`: its 12 bytes `[tag, w1, w2]` from
   the twin (`N - 3`) at `a - w4`, else from `N` (zeros).
3. The record's row: tag `"vVIE"` and kind (`w2 >> 30`) 0 with `w1 < 2^21`:
   entry row `w1` (byte `96 + 16 * w1` of `N - 2`); kind 2: shape row
   `(w2 >> 8) & (2^22 - 1)` (byte `16 n` of `N - 1`); else `N` (zeros, HOST).
4. DIRECT when the row's mode is DIRECT, its format code raw or structured, the
   view slot at most 112 and, for an entry row, its generation equals the
   record's (`w2 & (2^30 - 1)`); for a placed record by the arithmetic above
   (pools first, then the twin). The view's host slot: `N - 67 + s` for a
   piece view `s` < 64, `N - 115 + (s - 64)` for a pool view, `N - 3` for the
   twin's (112).
5. Per load: a uniform branch. DIRECT (and, for a load of an element of a
   structured buffer, a structured row: its own stride), the dwords at
   `offset + byte` of that view if `byte + 4 * count <= length`, else zeros;
   otherwise the load through the host's view at the table's slot.

## Bind (host, `crates/darner-gpu/src/table_buffers/bind.rs`)

The host passes `USER_TABLE_INDEX` for a table whose first record lies in the
twin, on 32 bytes, below 4 GiB, and is in the roll-out scope (`shader` all,
`shader:compute` compute dispatches only, `shader:transient` tables in the
title's transient pool only); else `u32::MAX`. Per entry it decides as the
shader would from the rows as they stand at the bind (`rows::resolve_bound`,
the rows' own `resolve_entry` / `resolve_placed`, the twin's reach, a
structured row for structured loads). A DIRECT entry (piece, pool or twin)
skips `table_entry`'s host work only if every stage of the bound pipeline that
declares it reads it resolved only: the translation carries per table
parameter the entries all of whose loads the shader resolves and those some
access reads through the host's view (`HostShader::table_reads`: byte and
16-bit loads, typed and unordered accesses, textures, constant buffers,
ray-tracing structures), and whether an entry is read at a place the code
computes (then none is skipped); a stage translated without it keeps the
host's path. The piece, pool or twin buffer of a skipped entry is kept with
the list. A table all such DIRECT or null is bound with its index alone; a
null entry counts only if the host slot at its place lies in the host heap and
shows no view (a null record has no row: the shader reads that slot).
`DARNER_TABLE_BUFFERS_VERIFY=1` does the host work for every entry as well and
counts DIRECT entries whose piece or pool left within two sends of their bind
(the window a title that releases memory still read would open; must be 0).

The bind line counts per frame the DIRECT entries by piece, pool and twin, of
them those skipped as read resolved only and those kept on the host's path as
a load needs the host view, and the host path's reasons.
