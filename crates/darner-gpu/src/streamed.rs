//! Streamed resources' physical chunks: written once by the loader, final
//! from their placement to their release. The mechanism is
//! `crate::finals` (class `Class::Streamed`); this module holds what the
//! pager says.
//!
//! Ported from CNF-Larp (recklessfish, GPL-3.0-or-later),
//! `crates/larp-gpu/src/streamed.rs`. Two front ends tell it:
//!
//! - **The title's own pager** (`apps/darner`'s `stream_pager` detours):
//!   [`placed`], [`released`], [`filled`], [`handed_out`], [`taken_back`],
//!   after [`set_windows`]. A chunk is kept by its address in window A and
//!   the card-facing address of the same bytes, in window B, is found
//!   through the windows. Off unless `DARNER_STREAMED_FINAL=1`. What the
//!   port source does with the title's other modules here goes through
//!   [`Hooks`] (none set).
//! - **The layer's own arena in the pager's place** (`crate::pager`,
//!   `apps/darner` `hooks`, with `DARNER_STREAM_ARENA=1` /
//!   `DARNER_PORTED_HOOKS=1`): [`placed_with`], [`released_with`],
//!   [`filled_with`], which take the windows at each call, act whenever
//!   called (the replacements being in place is their switch), and reach
//!   the mips, the texture events and the pieces directly.
//!
//! The windows are one store for both ([`set_windows`]); `crate::finals`
//! keys a range lying in window B at window A, so both front ends' ranges
//! answer in either window.
//!
//! **What the title says.** Every streamed resource is placed by its
//! store's place function on the streaming thread, and every place
//! function ends with a walk of the map's physical chunks that writes
//! their cache lines back on the console when the pager's two windows are
//! one. No place function writes a physical chunk, and no code of the
//! title's was found that writes one afterwards. A chunk goes back to the
//! pager through the pager's single-chunk free, or, for a chunk of the
//! tiny slab (below 0x801 bytes, whose 4 KiB block goes back through that
//! function only when it empties) and for a map with a page count, through
//! the map release, which walks the map's chunks. A freed range can be
//! handed out again at once, also to owners that write it and are never
//! placed (external allocations of the request pool, whose tiny chunks come
//! from the same slab). The three functions: the write-back walk
//! `xmem_pager_writeback_ranges_if_unaliased_q(map)` (0x1450F75C0, its 31
//! callers), `xmem_stream_free_single_chunk_q(address, size, is_physical)`
//! (0x144F8EB60) and `xmem_resource_map_release_q` (0x144F8EA40); the
//! windows are `xmem_pager_cpu_window_A` (0x149E1DAC0),
//! `xmem_pager_window_size` (0x149E1DAC8) and `xmem_pager_gpu_window_B`
//! (0x149E1DAD0).
//!
//! **What is done with it.** The front end detours the three functions and
//! tells this module of each placed physical chunk ([`placed`],
//! [`placed_with`]) and each released one ([`released`],
//! [`released_with`]). A placed chunk's range is final with a new
//! generation; a placement over a final range replaces it (the tiny slab
//! handing a range to another resource), a release ends it, and so does a
//! write of the layer's own (`crate::finals::written`: a buffer placed in
//! a chunk keeps its file's bind flags, so the GPU may write one). The
//! pages of a placed chunk that hold only loaded textures' bytes can have
//! their content given up ([`placed`], [`Hooks::placed_pages`];
//! [`placed_with`] through `crate::mips`). The pieces of the buffers whose
//! memory lies in a chunk are released by the allocator, when the memory
//! comes back to it (`crate::pager`, `crate::pieces`).
//!
//! **Where the GPU reads a chunk.** A buffer placed in a chunk is read at
//! its piece's address (`crate::pieces`), not in the chunk. With the
//! layer's own arena published as both windows (`crate::pager`) the two
//! windows are one and every address is its own.
//!
//! **Two windows.** The map names a chunk by its address in the pager's
//! CPU window (window A); the GPU is given `x - A + B` for `A <= x < A +
//! size` (window B). Ranges are kept at window A; every query of
//! `crate::finals` takes an address in either window. Before
//! [`set_windows`] nothing is made final.
//!
//! A line once a second says what it did ([`tick`]; diagnostics builds
//! also have [`report`]); `DARNER_STREAMED_FINAL_CHECK=1` checks the
//! title's statement (`crate::finals`).

// The hooks of the port source's other modules are not set (slice A2b).
#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, RwLock};

use crate::finals::{Class, Ended};

/// `DARNER_STREAMED_FINAL=1`: streamed chunks are final from placement to
/// release. Off by default, read once.
pub fn on() -> bool {
    crate::asked_for!("DARNER_STREAMED_FINAL")
}

/// The pager's windows, as the title's globals hold them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Windows {
    /// Window A's base (the CPU window).
    pub cpu: usize,
    /// The bytes of each window.
    pub size: usize,
    /// Window B's base (the GPU window).
    pub gpu: usize,
}

impl Windows {
    /// The address the GPU is given for title address `at`: moved from
    /// window A to window B; else itself.
    pub(crate) fn bound(&self, at: usize) -> usize {
        if at >= self.cpu && at - self.cpu < self.size { at - self.cpu + self.gpu } else { at }
    }
}

/// The windows: A's base, size, B's base. Size 0: not told yet.
static WINDOWS: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];

pub(crate) fn windows() -> Option<Windows> {
    // The size is stored last with release: a reader that sees it sees the
    // bases of the same call (the windows are told once).
    let size = WINDOWS[1].load(Ordering::Acquire);
    (size != 0).then(|| Windows {
        cpu: WINDOWS[0].load(Ordering::Relaxed),
        size,
        gpu: WINDOWS[2].load(Ordering::Relaxed),
    })
}

/// The stream pager's windows, read from the title after its pager's init:
/// window A at `a`, window B at `b`, `size` bytes each. Until this is
/// called nothing is made final, and every query answers "not final".
pub fn set_windows(a: usize, b: usize, size: usize) {
    let w = Windows { cpu: a, size, gpu: b };
    if windows() == Some(w) {
        return;
    }
    WINDOWS[0].store(a, Ordering::Relaxed);
    WINDOWS[2].store(b, Ordering::Relaxed);
    WINDOWS[1].store(size, Ordering::Release);
    tracing::debug!(
        cpu = format_args!("{a:#x}"),
        gpu = format_args!("{b:#x}"),
        size = format_args!("{size:#x}"),
        "streamed chunks: the pager's windows (a chunk's range is kept at its window-A address)"
    );
}

#[cfg(test)]
pub(crate) fn forget_windows_for_test() {
    WINDOWS[1].store(0, Ordering::Release);
    WINDOWS[0].store(0, Ordering::Relaxed);
    WINDOWS[2].store(0, Ordering::Relaxed);
}

/// [`set_windows`] from the windows a call of the layer's own arena carries.
fn note_windows(w: Windows) {
    set_windows(w.cpu, w.gpu, w.size);
}

/// The window-B address of title address `at` if it lies in window A (a
/// write of ours there meets a chunk's final range at that address).
pub(crate) fn alias(at: usize) -> Option<usize> {
    let w = windows()?;
    let bound = w.bound(at);
    (bound != at).then_some(bound)
}

/// The window-A address of `from` if `[from, to)` lies wholly in window B.
#[inline]
pub(crate) fn to_cpu(from: usize, to: usize) -> Option<usize> {
    let w = windows()?;
    (from >= w.gpu && to >= from && to - w.gpu <= w.size).then(|| from - w.gpu + w.cpu)
}

/// The part of `[from, to)` that lies in window B, moved to window A.
pub(crate) fn gpu_part(from: usize, to: usize) -> Option<(usize, usize)> {
    let w = windows()?;
    let (a, b) = (from.max(w.gpu), to.min(w.gpu + w.size));
    (a < b).then(|| (a - w.gpu + w.cpu, b - w.gpu + w.cpu))
}

/// What the port source does with its other modules at the pager's events;
/// each is optional (none: nothing done). The layer's own arena's entries
/// ([`placed_with`] and the others) reach those modules directly.
#[derive(Clone, Copy, Default)]
pub struct Hooks {
    /// The 4 KiB pages (window A, sorted, apart) lying wholly in the placed
    /// `chunks` that hold only loaded textures' bytes, already on the card:
    /// their content is given up after the placement (port source:
    /// `crate::mips::placed_pages`).
    pub placed_pages: Option<fn(chunks: &[(usize, usize)]) -> Vec<(usize, usize)>>,
    /// Told the placed chunks before they are made final (port source:
    /// `crate::mips::placed_arena_textures`).
    pub placed_textures: Option<fn(chunks: &[(usize, usize)])>,
    /// Told the bytes given up: discarded, reset, refused (port source:
    /// `crate::mips::given_up`).
    pub given_up: Option<fn(discarded: u64, reset: u64, refused: u64)>,
    /// A chunk (window A, bytes) is released: textures placed there are
    /// gone (port source: `crate::texevents::released`, at the window-B
    /// address).
    pub released_textures: Option<fn(at: usize, size: usize)>,
    /// The title filled a vertex buffer of `len` bytes at `memory`: its
    /// bytes go up (port source: `crate::pieces::filled`).
    pub filled: Option<fn(memory: usize, len: usize)>,
}

static HOOKS: RwLock<Hooks> =
    RwLock::new(Hooks { placed_pages: None, placed_textures: None, given_up: None, released_textures: None, filled: None });

/// Sets the hooks (replacing those set before).
pub fn set_hooks(hooks: Hooks) {
    *HOOKS.write().unwrap_or_else(|e| e.into_inner()) = hooks;
}

fn hooks() -> Hooks {
    *HOOKS.read().unwrap_or_else(|e| e.into_inner())
}

/// Placements and releases told.
static TOLD: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The title placed a resource whose physical chunks are `chunks`
/// (address in window A as its map names it, bytes): each is final from
/// now on, with a new generation, in place of any final range it overlaps.
/// Called by the front end's detour of the place functions' write-back
/// walk, on the thread whose place constructors ran. Nothing without
/// `DARNER_STREAMED_FINAL=1` or before [`set_windows`].
///
/// **The loaded textures' pages.** The 4 KiB pages [`Hooks::placed_pages`]
/// names have their content given up to the system with the range left
/// committed ([`give_up`]): nothing reads such a page after the place, its
/// bytes being textures' already on the card; a later hand-out of the range
/// writes it as ever.
pub fn placed(chunks: &[(usize, usize)]) {
    if !on() {
        return;
    }
    placed_now(chunks);
}

fn placed_now(chunks: &[(usize, usize)]) {
    if windows().is_none() {
        return;
    }
    TOLD[0].fetch_add(1, Ordering::Relaxed);
    let chunks: Vec<(usize, usize)> = chunks.iter().copied().filter(|&(title, size)| title != 0 && size != 0).collect();
    let hooks = hooks();
    // In window A, where the title's memory is.
    let given = hooks.placed_pages.map(|f| f(&chunks)).unwrap_or_default();
    if let Some(f) = hooks.placed_textures {
        f(&chunks);
    }
    for &(title, size) in &chunks {
        let Some(end) = title.checked_add(size) else { continue };
        crate::finals::make(Class::Streamed, title, end, title, "a placement");
    }
    give_up(&given, hooks.given_up);
}

/// The layer's own arena (`crate::pager`) placed a resource whose physical
/// chunks are `chunks` (address in window A as its map names it, bytes),
/// the pager's windows being `windows`: each is final from now on, with a
/// new generation, in place of any final range it overlaps (made at its
/// window-B address, the address the GPU is given; `crate::finals` keys it
/// at window A). Called by the front end's detour of
/// `xmem_pager_writeback_ranges_if_unaliased_q`, on the thread whose place
/// constructors ran.
///
/// **The loaded textures' pages** (the port source's; only with the mip
/// streaming replacements placed, `crate::mips::installed`). The place's
/// loaded textures were handed out with their bytes, detiled into upload
/// memory then (`crate::mips::hand_out_loaded`), and noted for this thread.
/// Here the 4 KiB pages that lie wholly inside those of this place's chunks
/// and inside the streaming arena (`crate::mips::placed_pages`) have their
/// content given up to the system with the range left committed
/// ([`give_up`]). Nothing reads such a page after the place: its bytes are
/// textures', whose views and objects are the handles'.
pub fn placed_with(windows: Windows, chunks: &[(usize, usize)]) {
    let _zone = darner_tracy::zone_fine!("streamed: chunks placed");
    note_windows(windows);
    TOLD[0].fetch_add(1, Ordering::Relaxed);
    let chunks: Vec<(usize, usize)> = chunks.iter().copied().filter(|&(title, size)| title != 0 && size != 0).collect();
    let mips = crate::mips::installed();
    // In window A, where the title's memory is.
    let given = if mips { crate::mips::placed_pages(&chunks) } else { Vec::new() };
    if mips {
        crate::mips::placed_arena_textures(&chunks);
    }
    for &(title, size) in &chunks {
        let start = windows.bound(title);
        let Some(end) = start.checked_add(size) else { continue };
        crate::finals::make(Class::Streamed, start, end, title, "a placement");
    }
    give_up(&given, Some(crate::mips::given_up));
}

/// The content of `pages` (title memory, committed; sorted, apart) goes back
/// to the system, the range left committed: `DiscardVirtualMemory`, which
/// takes the pages out of the process's working set at once; where it
/// refuses, `VirtualAlloc` with `MEM_RESET`. What each did goes to `told`
/// (`crate::mips::given_up` for the layer's own arena).
fn give_up(pages: &[(usize, usize)], told: Option<fn(u64, u64, u64)>) {
    use windows_sys::Win32::System::Memory::{DiscardVirtualMemory, MEM_RESET, PAGE_NOACCESS, VirtualAlloc};
    if pages.is_empty() {
        return;
    }
    let _zone = darner_tracy::zone!("streamed: loaded textures' pages given up");
    let (mut discarded, mut reset, mut refused) = (0u64, 0u64, 0u64);
    for &(a, b) in pages {
        let len = b - a;
        // SAFETY: committed pages of a chunk the title just placed that
        // hold only loaded textures' bytes, which are on the card now and
        // which nothing reads here again ([`Hooks::placed_pages`]).
        let done = unsafe { DiscardVirtualMemory(a as *mut _, len) } == 0;
        if done {
            discarded += len as u64;
            continue;
        }
        // SAFETY: as above; the protection is ignored for a reset.
        let done = !unsafe { VirtualAlloc(a as *const _, len, MEM_RESET, PAGE_NOACCESS) }.is_null();
        if done {
            reset += len as u64;
        } else {
            refused += len as u64;
        }
    }
    if let Some(f) = told {
        f(discarded, reset, refused);
    }
}

/// The title finished writing the vertices of a vertex-buffer editor copy
/// whose vertex buffer is `len` bytes at `memory` (0 if the owner has no
/// copy): its bytes go up ([`Hooks::filled`]). Called by the front end's
/// detours of the three fill functions, after each returns.
pub fn filled(memory: usize, len: usize) {
    if !on() || memory == 0 || len == 0 {
        return;
    }
    if let Some(f) = hooks().filled {
        f(memory, len);
    }
}

/// As [`filled`], from the layer's own arena's front end (the pager's
/// windows being `windows`): the bytes go up into the buffer's piece
/// (`crate::pieces`) whenever called.
pub fn filled_with(windows: Windows, memory: usize, len: usize) {
    let _zone = darner_tracy::zone_fine!("streamed: filled");
    if memory == 0 || len == 0 {
        return;
    }
    note_windows(windows);
    crate::pieces::filled(memory, len);
}

/// Which of the title's releases a [`released`] is.
#[derive(Clone, Copy, Debug)]
pub enum Release {
    /// The pager's single-chunk free of a physical chunk.
    Chunk,
    /// A physical chunk of a map the map release releases other than
    /// through that function.
    InMap,
}

/// The title gives the physical chunk at `title` (window A), `size` bytes,
/// back to the pager: what is final there stops being so. Called before
/// the title's function runs, so before the range can be handed out again.
pub fn released(title: usize, size: usize, how: Release) {
    if !on() {
        return;
    }
    released_now(title, size, how);
}

/// As [`released`], from the layer's own arena's front end (the pager's
/// windows being `windows`), whenever called: textures the title placed
/// there leave `crate::texevents` (the mip handles' registry; with the
/// replacements placed), and the range ends at its window-B address.
pub fn released_with(windows: Windows, title: usize, size: usize, how: Release) {
    let _zone = darner_tracy::zone_fine!("streamed: released");
    if crate::mips::installed() {
        crate::texevents::released(windows.bound(title), size.max(1));
    }
    note_windows(windows);
    TOLD[1].fetch_add(1, Ordering::Relaxed);
    let start = windows.bound(title);
    crate::finals::end(
        start,
        start.saturating_add(size.max(1)),
        match how {
            Release::Chunk => Ended::Released,
            Release::InMap => Ended::ReleasedInMap,
        },
    );
}

fn released_now(title: usize, size: usize, how: Release) {
    if let Some(f) = hooks().released_textures {
        f(title, size.max(1));
    }
    TOLD[1].fetch_add(1, Ordering::Relaxed);
    crate::finals::end(
        title,
        title.saturating_add(size.max(1)),
        match how {
            Release::Chunk => Ended::Released,
            Release::InMap => Ended::ReleasedInMap,
        },
    );
}

/// Where a write into title memory was seen ([`write_seen`]).
#[derive(Clone, Copy)]
pub(crate) enum Site {
    /// A copy of ours (`crate::host::copy_mapped`, `crate::watch::wrote`).
    Ours = 0,
    /// A read of the kernel's (`crate::watch::writing`, `kernel_writing`).
    Kernel,
    /// DirectStorage (`crate::watch::stream_written`, `title_memory_written`).
    Storage,
    /// What shaders wrote, put back (`crate::shadow`'s landings).
    Landed,
    /// A write fault on a guarded block, or a title copy about to write one.
    Guard,
}

const SITES: [&str; 5] = ["copies of ours", "kernel reads", "DirectStorage", "card writes landed", "guard faults"];

/// Final ranges ended per [`Site`] since the last line.
static ENDED_BY: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
/// Refreshes that met no final range (or the parts of one that lay
/// outside), and their bytes.
static OUTSIDE: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// A write into title memory `[at, at + len)` seen at `site`, before it is
/// made (or, for DirectStorage and our copies told after, before the
/// copies' next refresh); `copy_back`: what shaders wrote. The final ranges
/// it touches end (`crate::finals::written`). Nothing without
/// `DARNER_STREAMED_FINAL=1`. It takes the registry's lock, under which
/// nothing else is taken; the sites call it before the guards' or a copy's
/// lock where they take one.
#[inline]
pub(crate) fn write_seen(site: Site, at: usize, len: usize, copy_back: bool) {
    // (`DARNER_STREAM_WINDOWS=count`: the chunks it ends there, counted.)
    crate::streamwin::write_seen(at, len, copy_back);
    if !on() {
        return;
    }
    let n = crate::finals::written(at, len, copy_back);
    if n != 0 {
        ENDED_BY[site as usize].fetch_add(n as u64, Ordering::Relaxed);
    }
}

/// What a chunk the pager handed out is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkKind {
    /// A virtual (CPU) chunk of a map.
    Virtual = 0,
    /// A physical chunk of a map.
    Physical = 1,
}

/// The chunks the pager handed out and has not taken back, by their
/// window-A start: end and kind. Apart (a hand-out over an entry replaces
/// it: a take-back missed). Counting only.
pub(crate) struct Chunks {
    map: BTreeMap<usize, (usize, ChunkKind)>,
    /// Entries and bytes per kind.
    live: [(u64, u64); 2],
}

impl Chunks {
    pub(crate) const fn new() -> Self {
        Self { map: BTreeMap::new(), live: [(0, 0); 2] }
    }

    fn drop_entry(&mut self, start: usize) {
        if let Some((end, kind)) = self.map.remove(&start) {
            let l = &mut self.live[kind as usize];
            l.0 -= 1;
            l.1 -= (end - start) as u64;
        }
    }

    /// `[from, to)` handed out as `kind`, in place of what it overlaps.
    pub(crate) fn insert(&mut self, from: usize, to: usize, kind: ChunkKind) {
        if from >= to {
            return;
        }
        let over: Vec<usize> =
            self.map.range(..to).rev().take_while(|&(_, &(end, _))| end > from).map(|(&s, _)| s).collect();
        // The scan stops at the first entry ending at or before `from`; an
        // earlier one cannot reach further, the entries being apart.
        for s in over {
            self.drop_entry(s);
        }
        self.map.insert(from, (to, kind));
        let l = &mut self.live[kind as usize];
        l.0 += 1;
        l.1 += (to - from) as u64;
    }

    /// The chunk starting at `at` (of `kind` if given) taken back; whether
    /// there was one.
    pub(crate) fn remove(&mut self, at: usize, kind: Option<ChunkKind>) -> bool {
        match self.map.get(&at) {
            Some(&(_, k)) if kind.is_none_or(|kind| kind == k) => {
                self.drop_entry(at);
                true
            }
            _ => false,
        }
    }

    /// Calls `f` for the parts of `[from, to)` in order: in a chunk (its
    /// kind) or in none.
    pub(crate) fn each(&self, from: usize, to: usize, mut f: impl FnMut(usize, usize, Option<ChunkKind>)) {
        if from >= to {
            return;
        }
        let mut at = from;
        if let Some((_, &(end, kind))) = self.map.range(..=from).next_back()
            && end > from
        {
            at = end.min(to);
            f(from, at, Some(kind));
        }
        for (&start, &(end, kind)) in self.map.range(from + 1..to) {
            if start > at {
                f(at, start, None);
            }
            let e = end.min(to);
            f(start.max(at), e, Some(kind));
            at = e;
        }
        if at < to {
            f(at, to, None);
        }
    }

    /// Entries and bytes of `kind`.
    pub(crate) fn live(&self, kind: ChunkKind) -> (u64, u64) {
        self.live[kind as usize]
    }
}

static CHUNKS: RwLock<Chunks> = RwLock::new(Chunks::new());

/// `x` moved from window B to window A; else itself.
fn at_a(w: Option<Windows>, x: usize) -> usize {
    match w {
        Some(w) if x >= w.gpu && x - w.gpu < w.size => x - w.gpu + w.cpu,
        _ => x,
    }
}

/// The pager handed out `chunks` (address, bytes, kind) of a map: kept
/// until taken back (counting only, for [`outside`]). Nothing without
/// `DARNER_STREAMED_FINAL=1`.
pub fn handed_out(chunks: &[(usize, usize, ChunkKind)]) {
    if !on() {
        return;
    }
    let w = windows();
    let mut c = CHUNKS.write().unwrap_or_else(|e| e.into_inner());
    for &(at, size, kind) in chunks {
        if at != 0 && size != 0 {
            let a = at_a(w, at);
            c.insert(a, a.saturating_add(size), kind);
        }
    }
}

/// The pager takes back the chunk at `at` (of `kind` if known): no longer
/// kept. Nothing without `DARNER_STREAMED_FINAL=1`.
pub fn taken_back(at: usize, kind: Option<ChunkKind>) {
    if !on() || at == 0 {
        return;
    }
    let a = at_a(windows(), at);
    CHUNKS.write().unwrap_or_else(|e| e.into_inner()).remove(a, kind);
}

/// For `crate::ramcensus`: the windows, and the parts of the CPU window by
/// live chunk (start, end, kind; `None`: in no live chunk). Empty before
/// [`set_windows`]; the chunks are known only with `DARNER_STREAMED_FINAL=1`.
pub(crate) fn window_parts() -> Option<(Windows, Vec<(usize, usize, Option<ChunkKind>)>)> {
    let w = windows()?;
    let mut parts = Vec::new();
    CHUNKS.read().unwrap_or_else(|e| e.into_inner()).each(w.cpu, w.cpu + w.size, |a, b, kind| parts.push((a, b, kind)));
    Some((w, parts))
}

/// Where bytes refreshed outside any final range lie.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Place {
    /// In a live virtual chunk.
    Virtual = 0,
    /// In a live physical chunk that is not final (never placed, or ended).
    Physical,
    /// In the pager's windows, in no live chunk.
    Window,
    /// Outside the pager's windows.
    Elsewhere,
}

const PLACES: [&str; 4] =
    ["live virtual chunk", "live physical chunk not final", "pager windows, no live chunk", "outside the windows"];

/// How the copy refreshed is watched (`crate::shadow`'s state).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Watch {
    /// By the guards.
    Guards = 0,
    /// By the kernel's write watch.
    Kernel,
    /// Not watched.
    None,
    /// Not known yet.
    Unknown,
}

const WATCHES: [&str; 4] = ["guards", "kernel write watch", "not watched", "not known yet"];

/// Calls `f` for the parts of `[from, to)` by [`Place`], at window A.
pub(crate) fn classify(chunks: &Chunks, w: Option<Windows>, from: usize, to: usize, mut f: impl FnMut(Place, usize, usize)) {
    let mut pieces = [(from, to); 3];
    let mut n = 1;
    if let Some(w) = w {
        // Before window B, in it (moved to A), after it.
        let (b0, b1) = (w.gpu, w.gpu + w.size);
        let (lo, hi) = (from.clamp(b0, b1), to.clamp(b0, b1));
        pieces = [(from, lo.min(to)), (lo - w.gpu + w.cpu, hi - w.gpu + w.cpu), (hi.max(from), to)];
        n = 3;
    }
    for &(a, b) in &pieces[..n] {
        chunks.each(a, b, |x, y, kind| match kind {
            Some(ChunkKind::Virtual) => f(Place::Virtual, x, y),
            Some(ChunkKind::Physical) => f(Place::Physical, x, y),
            None => {
                let Some(w) = w else { return f(Place::Elsewhere, x, y) };
                let (lo, hi) = (x.max(w.cpu), y.min(w.cpu + w.size));
                if lo >= hi {
                    return f(Place::Elsewhere, x, y);
                }
                for (p, a, b) in [(Place::Elsewhere, x, lo), (Place::Window, lo, hi), (Place::Elsewhere, hi, y)] {
                    if a < b {
                        f(p, a, b);
                    }
                }
            }
        });
    }
}

/// Refreshes and bytes by place and watch since the last line.
static BY: [[[AtomicU64; 2]; 4]; 4] = [const { [const { [const { AtomicU64::new(0) }; 2] }; 4] }; 4];
/// Bytes and refreshes outside the windows per 1 GiB of address (the last
/// one holds all above).
const GIBS: usize = 1024;
static BY_GIB: [[AtomicU64; 2]; GIBS] = [const { [const { AtomicU64::new(0) }; 2] }; GIBS];
/// Bytes by (copy start, copy length, 64 KiB block at window A, place)
/// since the last top line.
static BLOCKS: Mutex<Option<HashMap<(usize, usize, usize, u8), u64>>> = Mutex::new(None);
const BLOCK: usize = 64 << 10;

/// A refresh of the copy at `copy` (start, length) took `ranges` (title
/// addresses) that lie in no final range (counted for [`tick`]); `watch`:
/// how the copy is watched.
pub(crate) fn outside(copy: (usize, usize), ranges: &[(usize, usize)], watch: Watch) {
    let bytes: usize = ranges.iter().map(|&(a, b)| b.saturating_sub(a)).sum();
    if bytes == 0 {
        return;
    }
    OUTSIDE[0].fetch_add(1, Ordering::Relaxed);
    OUTSIDE[1].fetch_add(bytes as u64, Ordering::Relaxed);
    let w = windows();
    let mut by = [0u64; 4];
    let mut gibs: Vec<(usize, u64)> = Vec::new();
    let mut blocks: Vec<((usize, usize, usize, u8), u64)> = Vec::new();
    {
        let chunks = CHUNKS.read().unwrap_or_else(|e| e.into_inner());
        for &(from, to) in ranges {
            classify(&chunks, w, from, to, |p, a, b| {
                by[p as usize] += (b - a) as u64;
                if p == Place::Elsewhere {
                    let g = (a >> 30).min(GIBS - 1);
                    match gibs.iter_mut().find(|e| e.0 == g) {
                        Some(e) => e.1 += (b - a) as u64,
                        None => gibs.push((g, (b - a) as u64)),
                    }
                }
                let mut at = a;
                while at < b {
                    let block = at / BLOCK * BLOCK;
                    let e = (block + BLOCK).min(b);
                    blocks.push(((copy.0, copy.1, block, p as u8), (e - at) as u64));
                    at = e;
                }
            });
        }
    }
    for (p, n) in by.into_iter().enumerate() {
        if n != 0 {
            BY[p][watch as usize][0].fetch_add(1, Ordering::Relaxed);
            BY[p][watch as usize][1].fetch_add(n, Ordering::Relaxed);
        }
    }
    for (g, n) in gibs {
        BY_GIB[g][0].fetch_add(1, Ordering::Relaxed);
        BY_GIB[g][1].fetch_add(n, Ordering::Relaxed);
    }
    let mut map = BLOCKS.lock().unwrap_or_else(|e| e.into_inner());
    let map = map.get_or_insert_with(HashMap::new);
    for (k, n) in blocks {
        *map.entry(k).or_insert(0) += n;
    }
}

/// The `n` ranges with the most bytes in `blocks`: adjacent blocks of one
/// copy and place merged. Each: from, to, place, copy start, copy length,
/// bytes.
fn top_ranges(blocks: HashMap<(usize, usize, usize, u8), u64>, n: usize) -> Vec<(usize, usize, u8, usize, usize, u64)> {
    let mut v: Vec<_> = blocks.into_iter().collect();
    v.sort_unstable_by_key(|&((start, len, block, p), _)| (start, len, p, block));
    let mut runs: Vec<(usize, usize, u8, usize, usize, u64)> = Vec::new();
    for ((start, len, block, p), bytes) in v {
        match runs.last_mut() {
            Some(r) if r.3 == start && r.4 == len && r.2 == p && r.1 == block => {
                r.1 = block + BLOCK;
                r.5 += bytes;
            }
            _ => runs.push((block, block + BLOCK, p, start, len, bytes)),
        }
    }
    runs.sort_unstable_by(|a, b| b.5.cmp(&a.5));
    runs.truncate(n);
    runs
}

/// The line, once a second (`crate::host`'s sweep), with
/// `DARNER_STREAMED_FINAL=1`.
pub(crate) fn tick() {
    use crate::finals::counts;
    static LAST: Mutex<Option<(u64, std::time::Instant)>> = Mutex::new(None);
    if !on() {
        return;
    }
    let frame = crate::frame::current();
    let now = std::time::Instant::now();
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let (since, at) = last.get_or_insert((frame, now));
    if now.duration_since(*at) < std::time::Duration::from_secs(1) {
        return;
    }
    let frames = frame.saturating_sub(*since).max(1) as f64;
    *since = frame;
    *at = now;
    drop(last);
    let c = counts::take(Class::Streamed);
    let told: [u64; 2] = std::array::from_fn(|i| TOLD[i].swap(0, Ordering::Relaxed));
    let ended: [u64; 5] = std::array::from_fn(|i| ENDED_BY[i].swap(0, Ordering::Relaxed));
    let outside: [u64; 2] = std::array::from_fn(|i| OUTSIDE[i].swap(0, Ordering::Relaxed));
    let per = |n: u64| n as f64 / frames;
    let mb = |n: u64| n as f64 / 1e6 / frames;
    let (ranges, bytes) = counts::now(Class::Streamed);
    let refresh = crate::finals::Path::Refresh as usize;
    let sites: Vec<String> = SITES.iter().zip(ended).map(|(name, n)| format!("{name} {:.2}", per(n))).collect();
    let check = if crate::finals::check::on(Class::Streamed) {
        format!(
            "{} ranges whose title bytes changed while final since the start (expected 0), {} unreadable; {:.1} \
             checksums ({:.2} MB) per frame",
            counts::ever(Class::Streamed, counts::EVER_CHANGED),
            counts::ever(Class::Streamed, counts::EVER_UNREADABLE),
            per(c[counts::CHECKS]),
            mb(c[counts::CHECK_BYTES]),
        )
    } else {
        "off (DARNER_STREAMED_FINAL_CHECK=1)".to_owned()
    };
    tracing::info!(
        "streamed chunks (DARNER_STREAMED_FINAL=1): final ranges {} ({:.1} MB); per frame: placed {:.2} ({:.2} MB in \
         {:.1} chunks), released {:.2} ({:.1} ranges ended, {:.1} in maps), replaced {:.2}, ended by a write {:.2} \
         [{}], remaps over final ranges {:.2}; refreshes of copies in final ranges: skipped {:.1} ({:.2} MB, {:.1} \
         with nothing else), copied once {:.1} ({:.2} MB); refreshes outside any final range {:.1} ({:.2} MB); \
         check: {}",
        ranges,
        bytes as f64 / 1e6,
        per(told[0]),
        mb(c[counts::MADE_BYTES]),
        per(c[counts::MADE]),
        per(told[1]),
        per(c[counts::ENDED + Ended::Released as usize]),
        per(c[counts::ENDED + Ended::ReleasedInMap as usize]),
        per(c[counts::ENDED + Ended::Replaced as usize]),
        per(ended.iter().sum::<u64>()),
        sites.join(", "),
        per(c[counts::REMAPS]),
        per(c[counts::SKIPS + refresh]),
        mb(c[counts::SKIP_BYTES + refresh]),
        per(c[counts::SKIPPED_WHOLE + refresh]),
        per(c[counts::UPLOADS + refresh]),
        mb(c[counts::UPLOAD_BYTES + refresh]),
        per(outside[0]),
        mb(outside[1]),
        check,
    );
    outside_lines(frame, frames);
}

/// The line of where refreshes outside final ranges lie (each [`tick`]),
/// and every 10 s the ranges with the most bytes.
fn outside_lines(frame: u64, frames: f64) {
    static TOP_LAST: Mutex<Option<(u64, std::time::Instant)>> = Mutex::new(None);
    let per = |n: u64| n as f64 / frames;
    let mb = |n: u64| n as f64 / 1e6 / frames;
    let by: [[[u64; 2]; 4]; 4] =
        std::array::from_fn(|p| std::array::from_fn(|w| std::array::from_fn(|i| BY[p][w][i].swap(0, Ordering::Relaxed))));
    let places: Vec<String> = PLACES
        .iter()
        .enumerate()
        .map(|(p, name)| {
            let (r, b): (u64, u64) = (by[p].iter().map(|x| x[0]).sum(), by[p].iter().map(|x| x[1]).sum());
            let split: Vec<String> =
                WATCHES.iter().enumerate().map(|(w, wn)| format!("{wn} {:.1}/{:.2}", per(by[p][w][0]), mb(by[p][w][1]))).collect();
            format!("{name} {:.1} ({:.2} MB; {})", per(r), mb(b), split.join(", "))
        })
        .collect();
    let mut gibs: Vec<(usize, u64, u64)> = (0..GIBS)
        .filter_map(|g| {
            let (r, b) = (BY_GIB[g][0].swap(0, Ordering::Relaxed), BY_GIB[g][1].swap(0, Ordering::Relaxed));
            (b != 0).then_some((g, r, b))
        })
        .collect();
    gibs.sort_unstable_by(|a, b| b.2.cmp(&a.2));
    let gibs: Vec<String> =
        gibs.iter().take(8).map(|&(g, r, b)| format!("{:#x} {:.1} ({:.2} MB)", g << 30, per(r), mb(b))).collect();
    let (live_v, live_p) = {
        let c = CHUNKS.read().unwrap_or_else(|e| e.into_inner());
        (c.live(ChunkKind::Virtual), c.live(ChunkKind::Physical))
    };
    tracing::info!(
        "streamed chunks, refreshes outside final ranges per frame (refreshes, MB; then per watch refreshes/MB): {}; \
         outside the windows by GiB: [{}]; pager chunks live: {} virtual ({:.1} MB), {} physical ({:.1} MB)",
        places.join("; "),
        gibs.join(", "),
        live_v.0,
        live_v.1 as f64 / 1e6,
        live_p.0,
        live_p.1 as f64 / 1e6,
    );
    let now = std::time::Instant::now();
    let mut last = TOP_LAST.lock().unwrap_or_else(|e| e.into_inner());
    let (since, at) = last.get_or_insert((frame, now));
    if now.duration_since(*at) < std::time::Duration::from_secs(10) {
        return;
    }
    let frames = frame.saturating_sub(*since).max(1) as f64;
    *since = frame;
    *at = now;
    drop(last);
    let blocks = BLOCKS.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
    let top: Vec<String> = top_ranges(blocks, 8)
        .into_iter()
        .map(|(a, b, p, start, len, bytes)| {
            format!(
                "{a:#x}..{b:#x} {:.3} MB ({}, copy {start:#x} + {len:#x})",
                bytes as f64 / 1e6 / frames,
                PLACES[p as usize]
            )
        })
        .collect();
    tracing::info!(
        "streamed chunks, refreshes outside final ranges: the 8 ranges with the most bytes in the last 10 s (64 KiB \
         blocks at window A, MB per frame): {}",
        top.join("; ")
    );
}

/// The frame lines (diagnostics; `crate::finals::report`, not called: they
/// take the counts [`tick`] takes).
#[cfg(feature = "diagnostics")]
pub(crate) fn report(frames: f64) {
    use crate::finals::Reader;
    use crate::finals::counts::*;
    let c = take(Class::Streamed);
    let told: [u64; 2] = std::array::from_fn(|i| TOLD[i].swap(0, Ordering::Relaxed));
    let per = |i: usize| c[i] as f64 / frames;
    let mb = |i: usize| c[i] as f64 / 1e6 / frames;
    let (now, now_bytes) = now(Class::Streamed);
    tracing::debug!(
        "  streamed chunks: now {} final ranges, {:.1} MB; per frame {:.1} placements of \
         {:.1} chunks ({:.2} MB), {:.1} releases; ranges ended by: a placement over them {:.1}, a release {:.1}, a \
         release in a map (tiny chunks, maps going back whole) {:.1}, a copy-back of shader writes {:.2}, another write \
         of ours {:.2}; {:.2} remaps of the runtime's over final ranges (nothing ended); since the start {} ranges \
         ended by copy-backs (final ranges the GPU wrote)",
        now,
        now_bytes as f64 / 1e6,
        told[0] as f64 / frames,
        per(MADE),
        mb(MADE_BYTES),
        told[1] as f64 / frames,
        per(ENDED + Ended::Replaced as usize),
        per(ENDED + Ended::Released as usize),
        per(ENDED + Ended::ReleasedInMap as usize),
        per(ENDED + Ended::CopiedBack as usize),
        per(ENDED + Ended::Written as usize),
        per(REMAPS),
        ever(Class::Streamed, EVER_COPIED_BACK),
    );
    tracing::debug!(
        "  streamed chunks per frame, not asked and not copied because final: buffer refreshes {:.0} pieces {:.2} MB \
         ({:.0} refreshes with nothing else to do), root views by size {:.0} pieces {:.2} MB ({:.0} whole); \
         copied once: buffer refreshes {:.0} ({:.2} MB), root views by size {:.0} ({:.2} MB); root views bound with a \
         size: {:.0} inside one final range, {:.1} partly in final ranges, {:.0} in none",
        per(SKIPS),
        mb(SKIP_BYTES),
        per(SKIPPED_WHOLE),
        per(SKIPS + 1),
        mb(SKIP_BYTES + 1),
        per(SKIPPED_WHOLE + 1),
        per(UPLOADS),
        mb(UPLOAD_BYTES),
        per(UPLOADS + 1),
        mb(UPLOAD_BYTES + 1),
        per(VIEWS_INSIDE),
        per(VIEWS_PARTLY),
        per(VIEWS_OUTSIDE),
    );
    let readers = ["other readers", "buffer refreshes", "root views by size"];
    tracing::debug!(
        "  streamed chunks per frame, read from title memory inside final ranges: {}; once per generation {:.2} MB; \
         by the check {:.2} MB",
        readers.iter().enumerate().map(|(i, w)| format!("{w} {:.2} MB", mb(READ_INSIDE + i))).collect::<Vec<_>>().join(", "),
        mb(READ_INSIDE + Reader::Once as usize),
        mb(READ_INSIDE + Reader::Check as usize),
    );
    if crate::finals::check::on(Class::Streamed) {
        tracing::debug!(
            "  streamed chunks checked (DARNER_STREAMED_FINAL_CHECK) per frame: {:.0} ranges checksummed again \
             ({:.1} MB read for checksums in all); since the start {} ranges whose title bytes changed while final \
             (expected 0), {} whose bytes could not be read at their first copy (not checked)",
            per(CHECKS),
            mb(CHECK_BYTES),
            ever(Class::Streamed, EVER_CHANGED),
            ever(Class::Streamed, EVER_UNREADABLE),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::finals::{final_generation, reset_for_test, test_lock, written};

    const A: usize = 0x1_8000_0000;
    const B: usize = 0x7_8000_0000;
    const SIZE: usize = 0x1_0000_0000;

    fn start() -> std::sync::MutexGuard<'static, ()> {
        let l = test_lock();
        reset_for_test();
        set_windows(A, B, SIZE);
        l
    }

    #[test]
    fn placed_chunk_is_final() {
        let _l = start();
        placed_now(&[(A + 0x10000, 0x10000), (A + 0x30000, 0x10000)]);
        let g1 = final_generation(A + 0x10000, 0x10000).unwrap();
        let g2 = final_generation(A + 0x30000, 0x100).unwrap();
        assert_ne!(g1, g2);
        assert_eq!(final_generation(A + 0x20000, 0x10), None);
        reset_for_test();
    }

    #[test]
    fn placement_over_replaces() {
        let _l = start();
        placed_now(&[(A + 0x10000, 0x10000)]);
        let g1 = final_generation(A + 0x10000, 0x10).unwrap();
        placed_now(&[(A + 0x18000, 0x10000)]);
        assert_eq!(final_generation(A + 0x10000, 0x10), None);
        let g2 = final_generation(A + 0x18000, 0x10000).unwrap();
        assert!(g2 > g1);
        reset_for_test();
    }

    #[test]
    fn release_ends() {
        let _l = start();
        placed_now(&[(A + 0x10000, 0x10000), (A + 0x20000, 0x800), (A + 0x20800, 0x800)]);
        released_now(A + 0x10000, 0x10000, Release::Chunk);
        assert_eq!(final_generation(A + 0x10000, 0x10), None);
        // A tiny chunk of the slab, going back through the map release.
        released_now(A + 0x20000, 0x800, Release::InMap);
        assert_eq!(final_generation(A + 0x20000, 0x10), None);
        assert!(final_generation(A + 0x20800, 0x800).is_some());
        // A whole map going back: all its chunks.
        placed_now(&[(A + 0x40000, 0x1000), (A + 0x41000, 0x1000)]);
        released_now(A + 0x40000, 0x2000, Release::InMap);
        assert_eq!(final_generation(A + 0x40000, 0x10), None);
        assert_eq!(final_generation(A + 0x41000, 0x10), None);
        // Size 0 still ends the chunk starting there.
        released_now(A + 0x20800, 0, Release::InMap);
        assert_eq!(final_generation(A + 0x20800, 0x10), None);
        reset_for_test();
    }

    #[test]
    fn own_write_ends() {
        let _l = start();
        placed_now(&[(A + 0x10000, 0x10000), (A + 0x30000, 0x10000)]);
        written(A + 0x10100, 4, false);
        assert_eq!(final_generation(A + 0x10000, 0x10), None);
        // Through window B, as a copy-back of shader writes would come.
        written(B + 0x30100, 4, true);
        assert_eq!(final_generation(A + 0x30000, 0x10), None);
        reset_for_test();
    }

    #[test]
    fn either_window_same_answer() {
        let _l = start();
        placed_now(&[(A + 0x10000, 0x10000)]);
        let g = final_generation(A + 0x10000, 0x10000);
        assert!(g.is_some());
        assert_eq!(final_generation(B + 0x10000, 0x10000), g);
        assert_eq!(final_generation(B + 0x18000, 0x100), g);
        assert_eq!(final_generation(B + 0x20000, 0x10), None);
        // Released through its window-A address, gone by window B too.
        released_now(A + 0x10000, 0x10000, Release::Chunk);
        assert_eq!(final_generation(B + 0x10000, 0x10), None);
        reset_for_test();
    }

    #[test]
    fn straddling_two_chunks_is_not_final() {
        let _l = start();
        placed_now(&[(A + 0x10000, 0x10000), (A + 0x20000, 0x10000)]);
        assert_eq!(final_generation(A + 0x1f000, 0x2000), None);
        assert_eq!(final_generation(B + 0x1f000, 0x2000), None);
        reset_for_test();
    }

    #[test]
    fn nothing_final_before_windows() {
        let _l = test_lock();
        reset_for_test();
        placed_now(&[(A + 0x10000, 0x10000)]);
        assert_eq!(final_generation(A + 0x10000, 0x10), None);
        assert_eq!(final_generation(B + 0x10000, 0x10), None);
        reset_for_test();
    }

    #[test]
    fn switch_off_by_default() {
        // The tests run without `DARNER_STREAMED_FINAL`.
        if std::env::var_os("DARNER_STREAMED_FINAL").is_some() {
            return;
        }
        let _l = start();
        placed(&[(A + 0x10000, 0x10000)]);
        assert_eq!(final_generation(A + 0x10000, 0x10), None);
        reset_for_test();
    }

    fn parts(c: &Chunks, from: usize, to: usize) -> Vec<(usize, usize, Option<ChunkKind>)> {
        let mut v = Vec::new();
        c.each(from, to, |a, b, k| v.push((a, b, k)));
        v
    }

    #[test]
    fn chunks_insert_remove() {
        use ChunkKind::*;
        let mut c = Chunks::new();
        c.insert(0x1000, 0x2000, Virtual);
        c.insert(0x3000, 0x5000, Physical);
        assert_eq!(c.live(Virtual), (1, 0x1000));
        assert_eq!(c.live(Physical), (1, 0x2000));
        // A hand-out over two entries replaces both.
        c.insert(0x1800, 0x3800, Physical);
        assert_eq!(c.live(Virtual), (0, 0));
        assert_eq!(c.live(Physical), (1, 0x2000));
        assert_eq!(parts(&c, 0x1000, 0x4000), vec![(0x1000, 0x1800, None), (0x1800, 0x3800, Some(Physical)), (0x3800, 0x4000, None)]);
        // Taken back only by its start, and by its kind when given.
        assert!(!c.remove(0x2000, None));
        assert!(!c.remove(0x1800, Some(Virtual)));
        assert!(c.remove(0x1800, Some(Physical)));
        assert_eq!(c.live(Physical), (0, 0));
        assert_eq!(parts(&c, 0x1000, 0x4000), vec![(0x1000, 0x4000, None)]);
    }

    #[test]
    fn chunks_each_cuts() {
        use ChunkKind::*;
        let mut c = Chunks::new();
        c.insert(0x1000, 0x2000, Virtual);
        c.insert(0x2000, 0x3000, Physical);
        c.insert(0x4000, 0x5000, Virtual);
        assert_eq!(
            parts(&c, 0x1800, 0x4800),
            vec![(0x1800, 0x2000, Some(Virtual)), (0x2000, 0x3000, Some(Physical)), (0x3000, 0x4000, None), (0x4000, 0x4800, Some(Virtual))]
        );
        assert_eq!(parts(&c, 0x2000, 0x2001), vec![(0x2000, 0x2001, Some(Physical))]);
        assert_eq!(parts(&c, 0x5000, 0x6000), vec![(0x5000, 0x6000, None)]);
        assert!(parts(&c, 0x6000, 0x6000).is_empty());
    }

    #[test]
    fn classify_by_place() {
        use ChunkKind::*;
        let w = Some(Windows { cpu: A, size: SIZE, gpu: B });
        let mut c = Chunks::new();
        c.insert(A + 0x10000, A + 0x20000, Virtual);
        c.insert(A + 0x20000, A + 0x30000, Physical);
        let run = |from: usize, to: usize| {
            let mut v = Vec::new();
            classify(&c, w, from, to, |p, a, b| v.push((p, a, b)));
            v
        };
        // At window A.
        assert_eq!(
            run(A + 0x18000, A + 0x38000),
            vec![(Place::Virtual, A + 0x18000, A + 0x20000), (Place::Physical, A + 0x20000, A + 0x30000), (Place::Window, A + 0x30000, A + 0x38000)]
        );
        // Through window B: the same answer at window A.
        assert_eq!(run(B + 0x18000, B + 0x38000), run(A + 0x18000, A + 0x38000));
        // Straddling window A's start.
        assert_eq!(run(A - 0x1000, A + 0x1000), vec![(Place::Elsewhere, A - 0x1000, A), (Place::Window, A, A + 0x1000)]);
        // Straddling window B's end.
        assert_eq!(
            run(B + SIZE - 0x1000, B + SIZE + 0x1000),
            vec![(Place::Window, A + SIZE - 0x1000, A + SIZE), (Place::Elsewhere, B + SIZE, B + SIZE + 0x1000)]
        );
        // Without windows: chunks, else elsewhere.
        let mut v = Vec::new();
        classify(&c, None, A + 0x28000, A + 0x40000, |p, a, b| v.push((p, a, b)));
        assert_eq!(v, vec![(Place::Physical, A + 0x28000, A + 0x30000), (Place::Elsewhere, A + 0x30000, A + 0x40000)]);
    }

    #[test]
    fn top_ranges_merge() {
        let mut m = HashMap::new();
        let copy = (0x7_0000_0000, 0x40000);
        m.insert((copy.0, copy.1, 0x10000, Place::Window as u8), 100);
        m.insert((copy.0, copy.1, 0x20000, Place::Window as u8), 200);
        m.insert((copy.0, copy.1, 0x30000, Place::Elsewhere as u8), 50);
        m.insert((copy.0, copy.1, 0x50000, Place::Window as u8), 10);
        let top = top_ranges(m, 2);
        assert_eq!(top, vec![(0x10000, 0x30000, Place::Window as u8, copy.0, copy.1, 300), (0x30000, 0x40000, Place::Elsewhere as u8, copy.0, copy.1, 50)]);
    }
}

/// Whether `[at, at + len)` lies in the pager's CPU window (window A), once the
/// windows are told ([`set_windows`]). Where streamed memory is, for
/// `crate::pieces`, with the title's own pager in place.
pub(crate) fn in_cpu_window(at: usize, len: usize) -> bool {
    windows().is_some_and(|w| at >= w.cpu && at.checked_add(len).is_some_and(|end| end <= w.cpu + w.size))
}
