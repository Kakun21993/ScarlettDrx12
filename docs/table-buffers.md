# Table buffers: row layouts (`DARNER_TABLE_BUFFERS=rows`)

Card tables from which a translated shader resolves a buffer shader view of a
descriptor table without a host view. Kept by
`crates/darner-gpu/src/table_buffers/rows.rs` (which also carries this text);
read by no shader yet. Words are little-endian `u32`.

## Fixed host view slots

`N` is the null slot every view index is clamped to
(`darner_shader::emit::view_heap_limit`). With the switch on, every host view
heap reserves 115 slots below it (the title's and the dynamic slots are sized
against `N - 115`); all are raw views (`R32_TYPELESS`):

| Slot | View slot (row w1 bits 0-7) | View |
|---|---|---|
| `N - 115 + v`, `v` < 48 | `64 + v` | pool view `v`: pool place `p = v / 12`, window `k = v % 12` (a null view while no pool is there) |
| `N - 67 + s`, `s` < 64 | `s` | piece view `s`: slot `s` of the pieces' range (a null view while no buffer is there) |
| `N - 3` | | the heap twin (the title's graphics heap after its first parts), whole, at most 2^29 bytes |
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
| w1 | 0-7 | DIRECT entry row: view slot (below 64 a piece view, from 64 a pool view); shape row: 0; HOST: reason (0 never written, 1 not a buffer SRV, 2 typed or whole, 3 not in one piece, 4 window-backed, 5 released, 6 no view, 7 across a pool's end) |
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
submission.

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
  - Else `d = t - base` (base: header w2-w3) below `64 * 2^28`: slot
    `d >> 28`, offset `d & (2^28 - 1)`, `L` bytes.
- Anything else: the host path.
