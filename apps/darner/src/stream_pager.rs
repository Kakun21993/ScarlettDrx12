//! Counting detours on the title's streaming pager (`DARNER_STREAM_PAGER=count`,
//! or `DARNER_STREAMED_FINAL=1` below; off by default). Each detour counts the call
//! and, where the arguments give it, the bytes, then calls the function as it
//! was with the same arguments and returns its result unchanged. A thread of
//! ours prints the counts once a second. This is the measuring step before the
//! pager is replaced: how often the title allocates, frees and places chunks.
//!
//! The hook tables and the map and chunk layouts are CNF-Larp's (recklessfish,
//! GPL-3.0-or-later), `apps/larp/src/hooks.rs`; the detour set follows its
//! streamed-chunk and pager hooks, here only passing through.
//!
//! With `DARNER_STREAMED_FINAL=1` the same detours are placed (counting only
//! without `DARNER_STREAM_PAGER=count`) and also tell `darner_gpu::streamed`
//! what Larp's `streamed_final` detours tell it: the windows after the
//! pager's init, each placement's physical chunks, the releases before the
//! title's function runs, the vertex-copy fills after; and, for counting
//! only, every map's chunks as handed out and taken back. The title's
//! functions all still run.
//!
//! With `DARNER_PIECES=1` (`crate::pieces`) the same detours are placed and
//! also tell `darner_gpu::pieces` what Larp's allocator and fill hooks tell
//! it: the piece range reserved after the pager's init, every chunk the
//! title's pager takes back (before its function runs) as released, and
//! the vertex-copy fills.
//!
//! With `DARNER_STREAM_WINDOWS=count` the same detours are placed and tell
//! `darner_gpu::streamwin` each placement's physical chunks and their
//! releases (the ones told to `streamed`), for counting only.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use darner_game::hooks::{Function, Hooks};
use darner_hle::heap_announce as log;
use darner_hle::streamed::{self, Release};

/// Whether the detours tell `streamed`: set once all of them are placed, the
/// releases with the placement (a placement told without its releases would
/// leave ranges final after their release).
static FINAL: AtomicBool = AtomicBool::new(false);

fn finals() -> bool {
    FINAL.load(Ordering::Acquire)
}

/// Whether the detours tell `pieces`: set once all of them are placed and
/// the pieces' replacements are (a piece made without its releases told
/// would outlive its memory).
static PIECES: AtomicBool = AtomicBool::new(false);

fn pieces() -> bool {
    PIECES.load(Ordering::Acquire)
}

/// Whether the detours tell `streamwin` (`DARNER_STREAM_WINDOWS=count`): set
/// once all of them are placed, as [`FINAL`].
static WINDOWED: AtomicBool = AtomicBool::new(false);

fn windowed() -> bool {
    WINDOWED.load(Ordering::Acquire)
}

/// `[at, at + len)` of the pager's memory goes back: the pieces over it are
/// released (at its window-A address).
fn piece_released(at: usize, len: usize) {
    if pieces() && at != 0 {
        darner_hle::pieces::released(crate::pieces::in_window_a(at), len);
    }
}

/// The most physical chunks a map counts (a byte).
const CHUNKS: usize = 255;

/// The functions as they were, by the rows below.
static ORIGINALS: [AtomicUsize; 11] = [const { AtomicUsize::new(0) }; 11];
const INIT: usize = 0;
const ALLOC_MAP: usize = 1;
const FREE_MAP: usize = 2;
const SPAN_ENCODE: usize = 3;
const READBACK_DEST: usize = 4;
const PLACED: usize = 5;
const CHUNK_FREED: usize = 6;
const MAP_RELEASED: usize = 7;
/// Rows 8 to 10: the three vertex-copy fills.
const VERTEX_FILL: usize = 8;

/// Calls since the last line, by the indices below, and the bytes of the
/// ones that have them.
static CALLS: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];
static BYTES: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
const C_INIT: usize = 0;
const C_ALLOC: usize = 1;
const C_FREE: usize = 2;
const C_SPAN: usize = 3;
const C_READBACK: usize = 4;
const C_PLACED: usize = 5;
const C_CHUNK_FREED: usize = 6;
const C_MAP_RELEASED: usize = 7;
const C_VERTEX: usize = 8;
const C_ALLOC_REFUSED: usize = 9;
const B_ALLOC: usize = 0;
const B_FREE: usize = 1;
const B_PLACED: usize = 2;
const B_CHUNK_FREED: usize = 3;

/// The addresses of the title's globals for the windows' base A, their size
/// and base B (set before the first detour is placed).
static WINDOWS: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];
/// What the last `xmem_pager_init` got (window size, pool size) and left in
/// the globals (A, size, B, result); `INIT_SEEN` counts its calls, for the
/// reporter to print once each.
static INIT_ARGS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static INIT_OUT: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static INIT_SEEN: AtomicU64 = AtomicU64::new(0);

fn count(what: usize) {
    CALLS[what].fetch_add(1, Ordering::Relaxed);
}

fn bytes(what: usize, n: u64) {
    BYTES[what].fetch_add(n, Ordering::Relaxed);
}

/// # Safety
/// Slot `row` of [`ORIGINALS`] holds the function as it was, of type `F`
/// (stored by the detour before the hook could be reached).
unsafe fn original<F: Copy>(row: usize) -> F {
    let at = ORIGINALS[row].load(Ordering::Acquire);
    // SAFETY: by the contract, a function pointer of type `F`.
    unsafe { std::mem::transmute_copy(&at) }
}

/// The bytes of a resource map's chunks: counts of virtual and physical
/// chunks at +0 and +1, chunks of 24 bytes `{source, destination, size}` from
/// +16, the physical ones after the virtual ones. Only the physical chunks
/// with `physical_only`.
///
/// # Safety
/// `map` is null or a resource map the title passed to one of its functions,
/// alive for the call.
unsafe fn map_bytes(map: *const u8, physical_only: bool) -> u64 {
    if map.is_null() {
        return 0;
    }
    // SAFETY: by the contract, the header and the chunks it counts.
    unsafe {
        let (virtuals, physicals) = (usize::from(map.read()), usize::from(map.add(1).read()));
        let first = if physical_only { virtuals } else { 0 };
        (first..virtuals + physicals)
            .map(|i| map.add(16 + 24 * i).cast::<u64>().add(2).read_unaligned())
            .fold(0u64, u64::wrapping_add)
    }
}

/// The physical chunks (destination in window A, bytes) of a resource map,
/// laid out as [`map_bytes`] reads it, into `out`; how many.
///
/// # Safety
/// [`map_bytes`]'.
unsafe fn physical_chunks(map: *const u8, out: &mut [(usize, usize); CHUNKS]) -> usize {
    if map.is_null() {
        return 0;
    }
    // SAFETY: by the contract, the header and the chunks it counts.
    unsafe {
        let (virtuals, physicals) = (usize::from(map.read()), usize::from(map.add(1).read()));
        for (i, slot) in out.iter_mut().enumerate().take(physicals) {
            let chunk = map.add(16 + 24 * (virtuals + i)).cast::<u64>();
            *slot = (chunk.add(1).read_unaligned() as usize, chunk.add(2).read_unaligned() as usize);
        }
        physicals
    }
}

/// All chunks (address, bytes, kind) of a resource map, laid out as
/// [`map_bytes`] reads it: the address at +8 of a chunk (CNF-Larp's
/// `pager::alloc_map` writes it there), the virtual chunks first.
///
/// # Safety
/// [`map_bytes`]'.
unsafe fn all_chunks(map: *const u8) -> Vec<(usize, usize, streamed::ChunkKind)> {
    if map.is_null() {
        return Vec::new();
    }
    // SAFETY: by the contract, the header and the chunks it counts.
    unsafe {
        let (virtuals, physicals) = (usize::from(map.read()), usize::from(map.add(1).read()));
        (0..virtuals + physicals)
            .map(|i| {
                let chunk = map.add(16 + 24 * i).cast::<u64>();
                let kind = if i < virtuals { streamed::ChunkKind::Virtual } else { streamed::ChunkKind::Physical };
                (chunk.add(1).read_unaligned() as usize, chunk.add(2).read_unaligned() as usize, kind)
            })
            .collect()
    }
}

/// Tells `streamed` the windows as the title's globals hold them, once the
/// pager's init set them (`set_windows` does nothing if they are as told).
fn tell_windows() {
    // SAFETY: as in `pager_init`.
    let read = |i: usize| unsafe { (WINDOWS[i].load(Ordering::Relaxed) as *const u64).read_volatile() as usize };
    let (a, size, b) = (read(0), read(1), read(2));
    if a != 0 && size != 0 {
        streamed::set_windows(a, b, size);
    }
}

/// In place of `xmem_pager_init(window_size, pool_size) -> bool`.
extern "system" fn pager_init(window_size: u64, pool_size: u64) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(u64, u64) -> u64 = unsafe { original(INIT) };
    count(C_INIT);
    INIT_ARGS[0].store(window_size, Ordering::Relaxed);
    INIT_ARGS[1].store(pool_size, Ordering::Relaxed);
    let result = original(window_size, pool_size);
    // SAFETY: the title's globals, eight bytes each, in its mapped image
    // (their addresses were stored before any detour could run).
    let read = |i: usize| unsafe { (WINDOWS[i].load(Ordering::Relaxed) as *const u64).read_volatile() };
    INIT_OUT[0].store(read(0), Ordering::Relaxed);
    INIT_OUT[1].store(read(1), Ordering::Relaxed);
    INIT_OUT[2].store(read(2), Ordering::Relaxed);
    INIT_OUT[3].store(result & 0xff, Ordering::Relaxed);
    INIT_SEEN.fetch_add(1, Ordering::Release);
    // (Pieces and the stream windows ask `streamed` where the CPU window is.)
    if finals() || pieces() || windowed() {
        tell_windows();
    }
    // The piece range beside the windows, of their size (Larp: by the same
    // call that reserves its arena).
    if pieces() && read(0) != 0 {
        crate::pieces::reserve(read(1) as usize);
    }
    result
}

/// In place of `xmem_pager_alloc_resource_map(cmds, map) -> bool`.
extern "system" fn pager_alloc_map(cmds: usize, map: *const u8) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize, *const u8) -> u64 = unsafe { original(ALLOC_MAP) };
    count(C_ALLOC);
    // SAFETY: the map the title passed, alive for this call.
    bytes(B_ALLOC, unsafe { map_bytes(map, false) });
    let result = original(cmds, map);
    if result & 0xff == 0 {
        count(C_ALLOC_REFUSED);
    } else if finals() {
        // What was handed out, for the counts of refreshes by place.
        // SAFETY: as above; the function filled the chunks' addresses.
        streamed::handed_out(&unsafe { all_chunks(map) });
    }
    result
}

/// In place of `xmem_pager_free_resource_map(cmds, map)`. The result register
/// is passed back as it comes.
extern "system" fn pager_free_map(cmds: usize, map: *const u8) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize, *const u8) -> u64 = unsafe { original(FREE_MAP) };
    count(C_FREE);
    // SAFETY: the map the title passed, alive for this call (read before the
    // function frees its chunks).
    bytes(B_FREE, unsafe { map_bytes(map, false) });
    if finals() {
        // SAFETY: as above.
        for (at, _, kind) in unsafe { all_chunks(map) } {
            streamed::taken_back(at, Some(kind));
        }
    }
    if pieces() && !map.is_null() {
        // SAFETY: as above.
        let (chunks, kept) = unsafe { (all_chunks(map), map.add(2).cast::<u16>().read_unaligned()) };
        let virtuals = chunks.iter().filter(|c| c.2 == streamed::ChunkKind::Virtual).count();
        // With a page count the last virtual chunk keeps its first `kept`
        // 4 KiB slots, and the title's walk takes one chunk fewer from the
        // first (Larp's `pager::free_map`).
        let mut walked = chunks.len();
        if kept != 0 && virtuals != 0 {
            let (at, size, _) = chunks[virtuals - 1];
            let keep = usize::from(kept) << 12;
            if keep < size {
                piece_released(at + keep, size - keep);
            }
            walked -= 1;
        }
        for &(at, size, _) in &chunks[..walked] {
            piece_released(at, size);
        }
    }
    original(cmds, map)
}

/// In place of `xmem_pager_span_encode(address, size) -> u64`.
extern "system" fn pager_span_encode(address: u64, size: u64) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(u64, u64) -> u64 = unsafe { original(SPAN_ENCODE) };
    count(C_SPAN);
    original(address, size)
}

/// In place of `xmem_readback_item_alloc_dest_q(item) -> i64`.
extern "system" fn readback_dest(item: usize) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize) -> u64 = unsafe { original(READBACK_DEST) };
    count(C_READBACK);
    original(item)
}

/// In place of `xmem_pager_writeback_ranges_if_unaliased_q(map)`: the map's
/// physical chunks are placed. The result register is passed back as it comes.
extern "system" fn chunks_placed(map: *const u8) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(*const u8) -> u64 = unsafe { original(PLACED) };
    count(C_PLACED);
    // SAFETY: the map the title passed, alive for this call.
    bytes(B_PLACED, unsafe { map_bytes(map, true) });
    let result = original(map);
    // The map's physical chunks are final from now on (Larp's `chunks_placed`,
    // which replaces the function; here it ran).
    if finals() || windowed() {
        tell_windows();
        let mut chunks = [(0usize, 0usize); CHUNKS];
        // SAFETY: as above.
        let n = unsafe { physical_chunks(map, &mut chunks) };
        if finals() {
            streamed::placed(&chunks[..n]);
        }
        if windowed() {
            darner_hle::streamwin::placed(&chunks[..n]);
        }
    }
    result
}

/// In place of `xmem_stream_free_single_chunk_q(address, size, is_physical)`.
extern "system" fn chunk_released(address: u64, size: u64, is_physical: u64) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(u64, u64, u64) -> u64 = unsafe { original(CHUNK_FREED) };
    count(C_CHUNK_FREED);
    bytes(B_CHUNK_FREED, size);
    // A physical chunk (a byte, in the low byte of its register) stops being
    // final before it can be handed out again (Larp's `chunk_released`).
    if finals() && is_physical & 0xff != 0 {
        streamed::released(address as usize, size as usize, Release::Chunk);
    }
    if windowed() && is_physical & 0xff != 0 {
        darner_hle::streamwin::released(address as usize, size as usize);
    }
    if finals() {
        let kind = if is_physical & 0xff != 0 { streamed::ChunkKind::Physical } else { streamed::ChunkKind::Virtual };
        streamed::taken_back(address as usize, Some(kind));
    }
    piece_released(address as usize, size as usize);
    original(address, size, is_physical)
}

/// In place of `xmem_resource_map_release_q(manager, map)`.
extern "system" fn map_released(manager: usize, map: *const u8) -> u64 {
    // SAFETY: the function as it was.
    let original: extern "system" fn(usize, *const u8) -> u64 = unsafe { original(MAP_RELEASED) };
    count(C_MAP_RELEASED);
    // The map's physical chunks that go back other than through the
    // single-chunk free (under 0x801 bytes, to the tiny slab; all of a map
    // with a page count at +2) stop being final first (Larp's `map_released`).
    if finals() && !map.is_null() {
        let mut chunks = [(0usize, 0usize); CHUNKS];
        // SAFETY: the map the title passed, alive for this call.
        let (whole, n) = unsafe { (map.add(2).cast::<u16>().read_unaligned() != 0, physical_chunks(map, &mut chunks)) };
        for &(address, size) in &chunks[..n] {
            if address != 0 && (whole || size < 0x801) {
                streamed::released(address, size, Release::InMap);
            }
        }
        // The map goes back: all its chunks stop being kept (an entry handed
        // out again since is kept unless it starts there with the same kind).
        // SAFETY: as above.
        for (at, _, kind) in unsafe { all_chunks(map) } {
            streamed::taken_back(at, Some(kind));
        }
    }
    // The same chunks, for the stream windows.
    if windowed() && !map.is_null() {
        let mut chunks = [(0usize, 0usize); CHUNKS];
        // SAFETY: the map the title passed, alive for this call.
        let (whole, n) = unsafe { (map.add(2).cast::<u16>().read_unaligned() != 0, physical_chunks(map, &mut chunks)) };
        for &(address, size) in &chunks[..n] {
            if whole || size < 0x801 {
                darner_hle::streamwin::released(address, size);
            }
        }
    }
    // The same chunks go back here; the rest through the single-chunk free.
    if pieces() && !map.is_null() {
        let mut chunks = [(0usize, 0usize); CHUNKS];
        // SAFETY: the map the title passed, alive for this call.
        let (whole, n) = unsafe { (map.add(2).cast::<u16>().read_unaligned() != 0, physical_chunks(map, &mut chunks)) };
        for &(address, size) in &chunks[..n] {
            if whole || size < 0x801 {
                piece_released(address, size);
            }
        }
    }
    original(manager, map)
}

/// In place of one of the three vertex-copy fills, `fn(owner, ...)` of at most
/// four integer arguments.
extern "system" fn vertex_filled<const N: usize>(owner: u64, b: u64, c: u64, d: u64) -> u64 {
    // SAFETY: the function as it was; its `rax` is passed back as it comes.
    let original: extern "system" fn(u64, u64, u64, u64) -> u64 = unsafe { original(VERTEX_FILL + N) };
    count(C_VERTEX);
    let result = original(owner, b, c, d);
    if (finals() || pieces()) && owner != 0 {
        // SAFETY: the owner the title passed, alive for this call: its current
        // copy at +32 (null if none was made), the copy's vertex buffer object
        // at +32 (null if its creation failed), which the copy keeps alive; the
        // buffer object's count at +8 (u32), stride in the low 12 bits at +0xC
        // and memory at +0x18 (Larp's `vertex_copy_filled`, `resource_at`).
        let (memory, len) = unsafe {
            let copy = (owner as *const u8).add(32).cast::<usize>().read_unaligned();
            let buffer = if copy == 0 { 0 } else { (copy as *const u8).add(32).cast::<usize>().read_unaligned() };
            if buffer == 0 {
                (0, 0)
            } else {
                let buffer = buffer as *const u8;
                let count = buffer.add(8).cast::<u32>().read_unaligned() as usize;
                let stride = usize::from(buffer.add(0xC).cast::<u16>().read_unaligned() & 0xFFF);
                (buffer.add(0x18).cast::<u64>().read_unaligned() as usize, count * stride)
            }
        };
        if finals() {
            streamed::filled(memory, len);
        }
        // The vertex copy's pieces take the new bytes (Larp: through
        // `streamed::filled`).
        if pieces() && memory != 0 {
            darner_hle::pieces::filled(crate::pieces::in_window_a(memory), len);
            // (And the stream windows' chunks there, `DARNER_STREAM_WINDOWS=1`.)
            darner_hle::streamwin::filled(crate::pieces::in_window_a(memory), len);
        }
    }
    result
}

/// Swaps the calls and bytes since the last line out.
fn take(of: &[AtomicU64]) -> Vec<u64> {
    of.iter().map(|a| a.swap(0, Ordering::Relaxed)).collect()
}

/// The thread that prints the counts once a second (a line only when
/// something was counted) and the pager init's arguments and results.
fn report() {
    let mb = |b: u64| b as f64 / (1024.0 * 1024.0);
    let mut inits = 0;
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
        let seen = INIT_SEEN.load(Ordering::Acquire);
        if seen != inits {
            inits = seen;
            let (a, o) = (&INIT_ARGS, &INIT_OUT);
            let at = |x: &AtomicU64| x.load(Ordering::Relaxed);
            log::info(format_args!(
                "stream pager (DARNER_STREAM_PAGER=count): init({:#x}, {:#x}) -> {}: window A {:#x}, size {:#x}, window B {:#x}",
                at(&a[0]),
                at(&a[1]),
                at(&o[3]),
                at(&o[0]),
                at(&o[1]),
                at(&o[2])
            ));
        }
        let (c, b) = (take(&CALLS), take(&BYTES));
        if c.iter().all(|&n| n == 0) {
            continue;
        }
        log::info(format_args!(
            "stream pager (DARNER_STREAM_PAGER=count) per second: init {}, alloc_map {} ({:.1} MB, {} refused), \
             free_map {} ({:.1} MB), span_encode {}, readback_dest {}, chunk placed {} ({:.1} MB), chunk freed {} \
             ({:.1} MB), map released {}, vertex fills {}",
            c[C_INIT],
            c[C_ALLOC],
            mb(b[B_ALLOC]),
            c[C_ALLOC_REFUSED],
            c[C_FREE],
            mb(b[B_FREE]),
            c[C_SPAN],
            c[C_READBACK],
            c[C_PLACED],
            mb(b[B_PLACED]),
            c[C_CHUNK_FREED],
            mb(b[B_CHUNK_FREED]),
            c[C_MAP_RELEASED],
            c[C_VERTEX]
        ));
    }
}

static INSTALLED: AtomicBool = AtomicBool::new(false);

/// Detours the pager's entries in the image at `base` whose build's table is
/// `hooks`, with `DARNER_STREAM_PAGER=count`, `DARNER_STREAMED_FINAL=1` or
/// the pieces' replacements placed; otherwise places nothing. All entry
/// bytes are compared first: one that differs places none. Call before the
/// title runs.
pub fn stream_pager(hooks: &'static Hooks, base: usize) {
    let counting = std::env::var("DARNER_STREAM_PAGER").as_deref() == Ok("count");
    let telling = streamed::on();
    let pieced = crate::pieces::told();
    let windows = darner_hle::streamwin::counting();
    if !counting && !telling && !pieced && !windows {
        return;
    }
    let (Some(p), Some(s)) = (hooks.stream_pager, hooks.streamed) else {
        log::say(true, format_args!("hook: none for this build (stream pager); nothing is placed"));
        return;
    };
    let f = [p.window_a, p.window_size, p.window_b];
    for (slot, rva) in WINDOWS.iter().zip(f) {
        slot.store(base + rva, Ordering::Relaxed);
    }
    let detours: [(&str, &Function, usize, usize); 11] = [
        ("xmem_pager_init", &p.init, pager_init as *const () as usize, INIT),
        ("xmem_pager_alloc_resource_map", &p.alloc_map, pager_alloc_map as *const () as usize, ALLOC_MAP),
        ("xmem_pager_free_resource_map", &p.free_map, pager_free_map as *const () as usize, FREE_MAP),
        ("xmem_pager_span_encode", &p.span_encode, pager_span_encode as *const () as usize, SPAN_ENCODE),
        ("xmem_readback_item_alloc_dest_q", &p.readback_dest, readback_dest as *const () as usize, READBACK_DEST),
        ("xmem_pager_writeback_ranges_if_unaliased_q", &s.place, chunks_placed as *const () as usize, PLACED),
        ("xmem_stream_free_single_chunk_q", &s.release, chunk_released as *const () as usize, CHUNK_FREED),
        ("xmem_resource_map_release_q", &s.release_map, map_released as *const () as usize, MAP_RELEASED),
        ("gbuf_vertex_copy_fill_q", &s.vertex_copy_fills[0], vertex_filled::<0> as *const () as usize, VERTEX_FILL),
        (
            "gbuf_vertex_copy_fill_from_editor_q",
            &s.vertex_copy_fills[1],
            vertex_filled::<1> as *const () as usize,
            VERTEX_FILL + 1,
        ),
        ("gbuf_vertex_copy_fill_b_q", &s.vertex_copy_fills[2], vertex_filled::<2> as *const () as usize, VERTEX_FILL + 2),
    ];
    // SAFETY: the table is for this exact image (its hash), mapped at `base`.
    let other = |f: &Function| unsafe { std::slice::from_raw_parts((base + f.rva) as *const u8, f.entry.len()) != f.entry };
    if let Some((name, f, ..)) = detours.iter().find(|(_, f, ..)| other(f)) {
        log::say(true, format_args!("hook: {name} at title+{:#x} is not the code the table was written for; none of the stream pager hooks is placed", f.rva));
        return;
    }
    let mut all = true;
    for (name, f, hook, row) in detours {
        // SAFETY: as above, and no title code runs yet.
        match unsafe { darner_loader::detour::detour(base + f.rva, f.entry, f.rip_relative, hook, &ORIGINALS[row]) } {
            Ok(()) => log::say(false, format_args!("hook: {name} at title+{:#x} (stream pager)", f.rva)),
            Err(e) => {
                log::say(true, format_args!(
                    "hook: {name} at title+{:#x} not placed: {e}; the hooks after it are not placed (stream pager)",
                    f.rva
                ));
                all = false;
                break;
            }
        }
    }
    if counting && !INSTALLED.swap(true, Ordering::Relaxed) {
        let _ = std::thread::Builder::new().name("darner-stream-pager".into()).spawn(report);
    }
    if telling && all {
        FINAL.store(true, Ordering::Release);
    }
    if windows && all {
        WINDOWED.store(true, Ordering::Release);
    } else if windows {
        log::say(true, format_args!("DARNER_STREAM_WINDOWS=count: not all stream pager hooks are placed; nothing is counted"));
    }
    if pieced && all {
        PIECES.store(true, Ordering::Release);
    } else if pieced {
        log::say(true, format_args!("DARNER_PIECES=1: not all stream pager hooks are placed; no buffer gets a piece"));
    }
    log::info(format_args!(
        "stream pager hooks placed (DARNER_STREAM_PAGER=count: {counting}; DARNER_STREAMED_FINAL=1: {}; \
         DARNER_PIECES=1: {}; DARNER_STREAM_WINDOWS=count: {}): the pager's calls are counted{}",
        telling && all,
        pieced && all,
        windows && all,
        if telling && all { ", and streamed chunks are final from placement to release" } else { "" }
    ));
    if telling && !all {
        log::say(true, format_args!("DARNER_STREAMED_FINAL=1: not all stream pager hooks are placed; no streamed chunk is final"));
    }
}
