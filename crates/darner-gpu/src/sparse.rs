//! Buffers whose card memory follows their use: ray tracing's structure memory and positions'
//! pool (`crate::rt`), the buffers of streamed buffers' pieces (`crate::pieces`) and the stream
//! windows (`crate::streamwin`), named by addresses that must not change but used in a part of
//! their size.
//!
//! Ported from CNF-Larp (recklessfish, GPL-3.0-or-later),
//! `crates/larp-gpu/src/sparse.rs`; adapted: the chunks' memory comes from a
//! small heap set of its own ([`Tiles`], in place of Larp's `heaps.rs`), it is
//! counted in `crate::cardledger` (in place of Larp's `hostmem`), [`send`]
//! takes the queue to map on and says whether the copy queue must wait for it
//! (in place of Larp's `Host::tiles_send` and `geometry_tiles_sent`), the ray
//! tracing classes and `LARP_RT_WHOLE` are left out, and the tests are new.
//! `crate::host`'s `pieces_send` calls [`send`] on the host's queue, where
//! the pieces' copies follow on the same queue and need no wait. The stream
//! windows (`crate::streamwin`, `DARNER_STREAM_WINDOWS=fill`) are buffers of
//! their own class ([`Class::Stream`]) on the same heaps and the same send,
//! their fills behind it on the same queue.
//!
//! **Two ways a buffer is kept.** A buffer of a class that `DARNER_PORTED_CORE_SPARSE` names
//! ([`sent`]; off by default) is a *ported-core* buffer: its chunks' memory is a piece of a heap
//! of `crate::heaps` (kind `Card`, [`crate::heaps::Tiles`]), counted in the memory account
//! (`crate::hostmem`, the pool of the buffer's [`Class`]), and its mappings go out through
//! `crate::host::ported_core_pieces` (`tiles_send`, `geometry_tiles_sent`) when [`send`] is given
//! the host. Ray tracing's classes ([`Class::Positions`], [`Class::Structures`]) are reserved only
//! that way; without the switch they are made whole. Every other buffer (the pieces' buffers
//! without the switch, the stream windows) takes its chunks from the heaps here ([`Tiles`],
//! counted in the card ledger) and is mapped on the queue [`send`] is given. Both kinds share
//! one registry: a send maps and unmaps every buffer's chunks, whichever way it is given its
//! queue.
//!
//! **The in-place side of hardware ray tracing** (`crate::hwrt`, `DARNER_HW_RT_RESERVED=1`,
//! off by default): its structure memory and positions' pool are ray tracing's classes made
//! with [`Sparse::reserved`], not ported-core buffers: their chunks come from the heaps here and
//! are counted in the card ledger as the kind the caller names (the structures' memory as
//! `AccelStructure`), and they are mapped by the same sends. Their unmappings go behind every
//! submission published so far, whichever way the send is given its queue ([`send`]).
//!
//! A [`Sparse`] is a D3D12 reserved buffer (`CreateReservedResource`): its address range is its
//! whole size, and card memory is mapped into it chunk by chunk, a chunk a whole number of
//! 64 KiB tiles (`ID3D12CommandQueue::UpdateTileMappings`, whose ranges count "in tiles (not
//! bytes)"; a reserved resource may "have tiles from multiple heaps"). A buffer's layout is
//! row-major, reserved or not, so its bytes are where a whole buffer's are.
//!
//! Reserved resources need tiled resources tier 1 (`D3D12_FEATURE_D3D12_OPTIONS`); below it
//! they "cannot be used, not even for buffers". The pieces' buffers and the stream windows need
//! tier 2, where writes to NULL mappings are dropped and reads of them give zeros (a read
//! rounded up past a piece's end may reach a chunk with no memory, and a copy queued for a
//! piece released since may run with its chunk unmapped). Below it, or where the creation
//! fails, [`Sparse::new`] makes nothing and the caller makes the buffer whole.
//!
//! "Mappings start off all NULL when a resource is initially created", and on tier 1 "GPU
//! reads or writes to NULL mappings are undefined": nothing may touch a chunk that is not
//! mapped. So what uses bytes of a buffer holds a [`Span`] of them ([`Sparse::span`]): each
//! chunk it touches counts one more user, and a chunk with no memory takes its piece then, at
//! the call, so that a want of heap memory is known where the work can still be refused. The
//! span's drop counts the users down. A chunk is unmapped (no memory), taken (its piece, the
//! mapping not yet on a queue) or mapped. A taken chunk whose users go to none gives its piece
//! back at once: nothing on a queue maps it. A mapped chunk with no user for [`IDLE_US`] is
//! unmapped: a structure freed and another built in its place a frame later costs no queue
//! operation.
//!
//! Acceleration structures (the ray-tracing specification, "Acceleration structure memory
//! restrictions"): "if a tile is ever mapped into an ASB and a non-ASB simultaneously ... this
//! is an error", so a piece is in one buffer at a time: it goes back to the heaps only after
//! its mapping to NULL has run ([`send`]), and a buffer that ends maps its chunks to NULL
//! before its pieces go. "Mapping a tile into or out of an acceleration structure invalidates
//! that tile's contents": a chunk is mapped before the first build into it, and unmapped only
//! with no user, so with no structure that lies in it.
//!
//! The queue operations ([`send`], ahead of a submission's lists): every taken chunk is mapped;
//! every chunk to be unmapped is mapped to NULL, and its piece goes back once the submissions
//! running then have finished (`crate::host::retire`). All of a buffer's mappings go to the one
//! queue, so they run in the order they were decided. Given the host (from
//! `crate::host::ported_core_pieces`, under the submission lock), the mappings go to the
//! drawing queue through `tiles_send`: those taken out behind every submission published so
//! far, the send marked for the second queue. Given a queue (`crate::host`'s `pieces_send`),
//! they go to that queue.
//!
//! The pieces' buffers are written from a copy queue (a piece's bytes going up), which nothing
//! above orders against the mapping queue. So a [`send`] that maps a chunk of theirs returns
//! true, and the copy queue must wait for the mapping queue before the copies of that
//! submission or any later one; for a ported-core buffer the send is followed by a signal of a
//! fence of its own on the drawing queue (`ported_core_pieces::geometry_tiles_sent`), which the
//! copy queue waits for (`copies_behind_tiles`). An unmapping needs no such wait: a chunk is
//! unmapped only when no piece holds it, and one a piece takes after that is mapped anew, behind
//! the unmapping on the same queue.
//!
//! Lock order: [`SPARSE`] is taken under any of `crate::rt`'s locks (a span dropped with a
//! structure's record, a range of the positions' pool, what a top level holds or what a heap
//! slot shows, under the lock of what held it) and under `crate::pieces`' state (a piece's
//! span taken and dropped), never before one; under it only the heaps' lock may be taken. A
//! chunk's piece is taken with [`SPARSE`] let go ([`Sparse::span`]), a new heap is made with no
//! lock of the heaps held, and pieces a release gives back are dropped (the heaps' lock, maybe a
//! heap released) with [`SPARSE`] let go. The submission lock is held around a [`send`] given
//! the host and never taken under [`SPARSE`]; nothing is retired under it.

// (Some of it is for the front end, which is later work.)
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::core::Interface;

/// D3D12's tile.
const TILE: u64 = D3D12_TILED_RESOURCE_TILE_SIZE_IN_BYTES as u64;

/// How long a mapped chunk stands with no user before it is unmapped, in microseconds.
const IDLE_US: u64 = 2_000_000;

/// Whether a chunk whose last user went at `at` has stood idle for [`IDLE_US`] at `now`.
fn idle_due(at: u64, now: u64) -> bool {
    at + IDLE_US <= now
}

/// Whether a chunk queued idle at `queued` may be unmapped: mapped, with no user, and not used
/// again since (its idle time still the one it was queued with).
fn unmappable(mapped: bool, users: u32, idle_at: Option<u64>, queued: u64) -> bool {
    mapped && users == 0 && idle_at == Some(queued)
}

/// What a buffer is for, for the counts.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum Class {
    /// The positions' pool.
    Positions = 0,
    /// The title's structure memory.
    Structures = 1,
    /// The buffers of streamed buffers' pieces.
    Geometry = 2,
    /// The write-once stream windows (`crate::streamwin`, `DARNER_STREAM_WINDOWS=fill`).
    Stream = 3,
}

/// How many [`Class`]es there are.
const CLASSES: usize = 4;

impl Class {
    /// The pool of the memory account a ported-core buffer's chunks' memory is counted in.
    fn pool(self) -> crate::hostmem::Pool {
        match self {
            Class::Positions | Class::Structures => crate::hostmem::Pool::RayTracing,
            Class::Geometry | Class::Stream => crate::hostmem::Pool::Geometry,
        }
    }

    /// The least tiled resources tier a buffer of it is reserved at: where nothing touches a
    /// chunk that is not mapped, the first; where a read or a late write may (module comment,
    /// the pieces' buffers and the stream windows), the second.
    fn tier(self) -> i32 {
        match self {
            Class::Positions | Class::Structures => D3D12_TILED_RESOURCES_TIER_1.0,
            // (A fill queued for a chunk released before its mapping went out writes a NULL
            // mapping: dropped only from tier 2.)
            Class::Geometry | Class::Stream => D3D12_TILED_RESOURCES_TIER_2.0,
        }
    }

    /// Ray tracing's classes: reserved only as ported-core buffers, or by [`Sparse::reserved`].
    fn ray_tracing(self) -> bool {
        matches!(self, Class::Positions | Class::Structures)
    }
}

/// A reserved buffer, mapped where it is used. Its memory is let go when the last holder drops
/// it: the owner and every [`Span`] of it.
pub(crate) struct Sparse {
    id: u64,
    resource: ID3D12Resource,
    width: u64,
    /// A chunk's bytes: whole tiles.
    chunk: u64,
    class: Class,
    /// A ported-core buffer (module comment): its chunks' memory from `crate::heaps`.
    ported: bool,
    /// The card ledger's kind its chunks of the heaps here are counted as.
    used: crate::cardledger::Kind,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Sparse {}
// SAFETY: as above.
unsafe impl Sync for Sparse {}

/// Chunks `first` to `last` of a [`Sparse`] in use: mapped from the next send on, and not
/// unmapped while the span is held.
pub(crate) struct Span {
    sparse: Arc<Sparse>,
    first: u32,
    last: u32,
}

/// A chunk's memory: a piece of a heap of `crate::heaps` (a ported-core buffer's) or of the
/// heaps here.
enum Piece {
    Heaps(crate::heaps::Tiles),
    Own(Tiles),
}

impl Piece {
    fn heap(&self) -> &ID3D12Heap {
        match self {
            Piece::Heaps(t) => t.heap(),
            Piece::Own(t) => t.heap(),
        }
    }

    fn at(&self) -> u64 {
        match self {
            Piece::Heaps(t) => t.at(),
            Piece::Own(t) => t.at(),
        }
    }
}

/// A chunk with memory: its users, its piece, whether its mapping was sent, and since when it
/// has had no user (the time its last user went, in [`crate::host::now_us`]'s microseconds).
struct Chunk {
    users: u32,
    tiles: Piece,
    mapped: bool,
    idle_at: Option<u64>,
}

/// A buffer alive, by its id: its chunks with memory, by index. `dead`: its owner and spans are
/// gone; its mapped chunks are mapped to NULL at the next [`send`], then it goes.
struct Entry {
    resource: ID3D12Resource,
    chunk: u64,
    width: u64,
    class: Class,
    ported: bool,
    chunks: BTreeMap<u32, Chunk>,
    dead: bool,
}

/// The buffers alive and the work for the next [`send`]: chunks taken (to be mapped), chunks
/// whose last user went (by that time, oldest first; one used again since is passed over), and
/// buffers ended with chunks mapped.
struct Registry {
    buffers: BTreeMap<u64, Entry>,
    next: u64,
    to_map: BTreeSet<(u64, u32)>,
    idle: VecDeque<(u64, u64, u32)>,
    dead: Vec<u64>,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Registry {}

static SPARSE: Mutex<Registry> =
    Mutex::new(Registry { buffers: BTreeMap::new(), next: 0, to_map: BTreeSet::new(), idle: VecDeque::new(), dead: Vec::new() });

fn registry() -> std::sync::MutexGuard<'static, Registry> {
    SPARSE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether [`send`] has work: set under [`SPARSE`]'s lock, read without it.
static PENDING: AtomicBool = AtomicBool::new(false);

/// Whether the mappings of `class`'s buffers reach the queues as ported-core buffers (the port
/// source's `Host::tiles_send`; in Darner `crate::host::ported_core_pieces`, by
/// `DARNER_PORTED_CORE_SPARSE`: `geometry` for the pieces' buffers alone, `1` for every class
/// but the stream windows). Off by default: ray tracing's buffers are made whole and the
/// pieces' buffers are kept the other way (module comment).
fn sent(class: Class) -> bool {
    match class {
        Class::Stream => false,
        _ => crate::host::ported_core_pieces::sparse(class == Class::Geometry),
    }
}

/// The device's tiled resources tier, asked once (-1: not yet).
static TIER: AtomicI32 = AtomicI32::new(-1);
/// The tier ported-core buffers are made at, decided once (-1: not yet; 0: none).
static PORTED_TIER: AtomicI32 = AtomicI32::new(-1);

/// Per [`Class`]: reserved buffers alive, their bytes, bytes of chunks with memory, chunks
/// mapped; buffers made whole in place of reserved ones and spans refused for want of heap
/// memory, since the start; chunks mapped and unmapped since the last report.
static BUFFERS: [AtomicU64; CLASSES] = [const { AtomicU64::new(0) }; CLASSES];
static RESERVED: [AtomicU64; CLASSES] = [const { AtomicU64::new(0) }; CLASSES];
static HELD: [AtomicU64; CLASSES] = [const { AtomicU64::new(0) }; CLASSES];
static MAPPED: [AtomicU64; CLASSES] = [const { AtomicU64::new(0) }; CLASSES];
static WHOLE: [AtomicU64; CLASSES] = [const { AtomicU64::new(0) }; CLASSES];
static REFUSED: [AtomicU64; CLASSES] = [const { AtomicU64::new(0) }; CLASSES];
static MAPS: [AtomicU64; CLASSES] = [const { AtomicU64::new(0) }; CLASSES];
static UNMAPS: [AtomicU64; CLASSES] = [const { AtomicU64::new(0) }; CLASSES];
/// Per [`Class`], since the last report: chunks given a heap's piece with the registry's lock
/// let go ([`Sparse::span`]), and of those, chunks another thread had given memory meanwhile
/// (the piece went back).
static UNLOCKED: [AtomicU64; CLASSES] = [const { AtomicU64::new(0) }; CLASSES];
static LOST: [AtomicU64; CLASSES] = [const { AtomicU64::new(0) }; CLASSES];
/// Per [`Class`]: bytes of chunks mapped with no user, waiting out [`IDLE_US`] (or their
/// buffer's end) before they are unmapped. Under [`SPARSE`]'s lock, read without it.
static IDLE: [AtomicU64; CLASSES] = [const { AtomicU64::new(0) }; CLASSES];
/// Bytes of chunks with memory of `crate::heaps` (ported-core buffers', every class).
static HELD_PORTED: AtomicU64 = AtomicU64::new(0);

fn idle_sub(class: Class, bytes: u64) {
    let _ = IDLE[class as usize].fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| Some(v.saturating_sub(bytes)));
}

fn held_add(class: Class, ported: bool, bytes: u64) {
    HELD[class as usize].fetch_add(bytes, Ordering::Relaxed);
    if ported {
        HELD_PORTED.fetch_add(bytes, Ordering::Relaxed);
    }
}

fn held_sub(class: Class, ported: bool, bytes: u64) {
    HELD[class as usize].fetch_sub(bytes, Ordering::Relaxed);
    if ported {
        HELD_PORTED.fetch_sub(bytes, Ordering::Relaxed);
    }
}

/// A class's memory now, in every build, for the frame line of
/// `crate::host::ported_core_pieces`: reserved buffers alive and their bytes, bytes of chunks
/// with memory (taken or mapped), of them mapped with no user (idle), chunks mapped.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct Held {
    pub(crate) buffers: u64,
    pub(crate) reserved: u64,
    pub(crate) held: u64,
    pub(crate) idle: u64,
    pub(crate) mapped: u64,
}

/// [`Held`] of `class`, without taking the counts since the last report. ([`held`] gives the
/// bytes held and chunks mapped alone.)
pub(crate) fn held_now(class: Class) -> Held {
    let i = class as usize;
    let get = |a: &[AtomicU64; CLASSES]| a[i].load(Ordering::Relaxed);
    Held { buffers: get(&BUFFERS), reserved: get(&RESERVED), held: get(&HELD), idle: get(&IDLE), mapped: get(&MAPPED) }
}

/// Bytes of chunks with memory of `crate::heaps` (what of its tiles the reserved buffers hold;
/// the rest of the tiles taken waits for the submissions that may use them).
pub(crate) fn held_all() -> u64 {
    HELD_PORTED.load(Ordering::Relaxed)
}

/// The device's tiled resources tier (0 where it is not known).
fn tier(device: &ID3D12Device) -> i32 {
    let known = TIER.load(Ordering::Relaxed);
    if known >= 0 {
        return known;
    }
    let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS::default();
    // SAFETY: a plain query into a struct of its size.
    let asked = unsafe { device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS, (&raw mut options).cast(), size_of_val(&options) as u32) };
    let tier = if asked.is_ok() { options.TiledResourcesTier.0 } else { 0 };
    TIER.store(tier, Ordering::Relaxed);
    if tier < D3D12_TILED_RESOURCES_TIER_2.0 {
        tracing::warn!(tier, "sparse: tiled resources below tier 2 on the host device: the buffers of streamed buffers' pieces are made whole");
    } else {
        tracing::info!(tier, "sparse: the buffers of streamed buffers' pieces are reserved buffers, mapped where they are used");
    }
    tier
}

/// The tier ported-core buffers are made at (0: none), decided once from the device's
/// ([`tier`]) and the switches below.
fn ported_tier(device: &ID3D12Device) -> i32 {
    let known = PORTED_TIER.load(Ordering::Relaxed);
    if known >= 0 {
        return known;
    }
    let mut tier = tier(device);
    // Merge note: the mappings go to the queues through the port source's `Host::tiles_send` and
    // `Host::geometry_tiles_sent`, called from the port source's `Host::submit` ([`send`]). In Darner
    // those are sent only with `DARNER_PORTED_CORE_SPARSE` ([`sent`]); without it a reserved buffer
    // would never have memory mapped: every buffer is made whole.
    if !crate::host::ported_core_pieces::sparse_any() {
        if tier >= D3D12_TILED_RESOURCES_TIER_1.0 {
            tracing::info!(
                tier,
                "no reserved buffers (their tile mappings' sends are off: DARNER_PORTED_CORE_SPARSE): ray tracing's \
                 structure memory, positions' pool and streamed geometry's buffers are made whole"
            );
        }
        PORTED_TIER.store(0, Ordering::Relaxed);
        return 0;
    }
    // `DARNER_RT_WHOLE`: the buffers are made whole whatever the device has, for a frame
    // capture: a replay builds the structures again in buffers it maps itself, and one of a
    // capture with reserved buffers stopped the card in a structure build (NVIDIA Nsight
    // Graphics 2026.4 under Proton; whether the mappings are why is not shown).
    // `DARNER_WINE_NO_SPARSE` (on by default under Wine; `=0` turns it off): no reserved
    // buffers. A session on an RTX 5070 Ti (driver 620.73, Proton + vkd3d) ended with the
    // whole PC down, the kernel saying `intermapRegisterDmaMapping: Failed to insert new
    // mapping node` and `gpu_vaspace.c:1846/4155` asserts: the GPU virtual address space
    // map/unmap paths that vkd3d's sparse binding (UpdateTileMappings -> vkQueueBindSparse)
    // drives at every chunk map/unmap. Whole buffers take no such path.
    let no_sparse = match std::env::var("DARNER_WINE_NO_SPARSE") {
        Ok(v) => v != "0",
        Err(_) => crate::host::on_wine(),
    };
    if tier >= D3D12_TILED_RESOURCES_TIER_1.0 && no_sparse {
        tracing::warn!(
            tier,
            "DARNER_WINE_NO_SPARSE: no reserved buffers (NVIDIA GPU VA mapping crash under Wine); ray tracing's \
             structure memory, positions' pool and streamed geometry's buffers are made whole (DARNER_WINE_NO_SPARSE=0 to undo)"
        );
        tier = 0;
        PORTED_TIER.store(tier, Ordering::Relaxed);
        return tier;
    }
    if tier >= D3D12_TILED_RESOURCES_TIER_1.0 && std::env::var_os("DARNER_RT_WHOLE").is_some() {
        tracing::info!(
            tier,
            "DARNER_RT_WHOLE: ray tracing's structure memory and positions' pool are made whole although the host \
             device has tiled resources"
        );
        tier = 0;
        PORTED_TIER.store(tier, Ordering::Relaxed);
        return tier;
    }
    PORTED_TIER.store(tier, Ordering::Relaxed);
    if tier < D3D12_TILED_RESOURCES_TIER_1.0 {
        tracing::warn!(
            tier,
            "no tiled resources on the host device: ray tracing's structure memory and positions' pool and the buffers of \
             streamed geometry are made whole"
        );
    } else {
        tracing::info!(
            tier,
            "tiled resources on the host device: ray tracing's structure memory and positions' pool are reserved buffers, \
             mapped where they are used; the buffers of streamed geometry too from tier 2"
        );
    }
    tier
}

/// The tier [`Sparse::reserved`] buffers are made at, decided once (-1: not yet; 0: none).
static HW_RT_TIER: AtomicI32 = AtomicI32::new(-1);

/// The tier the in-place side's reserved buffers ([`Sparse::reserved`]) are made at (0: none),
/// decided once from the device's ([`tier`]) with the same switches as [`ported_tier`]:
/// `DARNER_WINE_NO_SPARSE` (on by default under Wine) and `DARNER_RT_WHOLE` make every buffer
/// whole.
fn hw_rt_tier(device: &ID3D12Device) -> i32 {
    let known = HW_RT_TIER.load(Ordering::Relaxed);
    if known >= 0 {
        return known;
    }
    let mut tier = tier(device);
    let no_sparse = match std::env::var("DARNER_WINE_NO_SPARSE") {
        Ok(v) => v != "0",
        Err(_) => crate::host::on_wine(),
    };
    if tier >= D3D12_TILED_RESOURCES_TIER_1.0 && no_sparse {
        tracing::warn!(
            tier,
            "DARNER_HW_RT_RESERVED with DARNER_WINE_NO_SPARSE: no reserved buffers (NVIDIA GPU VA mapping crash under \
             Wine); the in-place structure memory and positions' pool are made whole"
        );
        tier = 0;
    } else if tier >= D3D12_TILED_RESOURCES_TIER_1.0 && std::env::var_os("DARNER_RT_WHOLE").is_some() {
        tracing::info!(tier, "DARNER_RT_WHOLE: the in-place structure memory and positions' pool are made whole");
        tier = 0;
    } else if tier < D3D12_TILED_RESOURCES_TIER_1.0 {
        tracing::warn!(
            tier,
            "DARNER_HW_RT_RESERVED: no tiled resources on the host device; the in-place structure memory and positions' \
             pool are made whole"
        );
    }
    HW_RT_TIER.store(tier, Ordering::Relaxed);
    tier
}

/// A buffer of `class` was made whole where a reserved one was asked for (counted).
pub(crate) fn whole(class: Class) {
    WHOLE[class as usize].fetch_add(1, Ordering::Relaxed);
}

/// Round a non-empty byte width up to whole chunks without overflowing.
fn round_up_to_chunk(size: u64, chunk: u64) -> Option<u64> {
    if chunk == 0 {
        return None;
    }
    let size = size.max(1);
    let remainder = size % chunk;
    if remainder == 0 {
        Some(size)
    } else {
        size.checked_add(chunk - remainder)
    }
}

/// The inclusive chunk range touched by a byte span, clamped to the buffer.
fn span_chunks(width: u64, chunk: u64, at: u64, len: u64) -> Option<(u32, u32)> {
    if chunk == 0 || at >= width {
        return None;
    }
    // A zero-length use still holds the byte at `at`. Saturation makes an oversized range cover
    // the remaining buffer instead of wrapping back to an earlier chunk.
    let end = at.saturating_add(len.max(1)).min(width);
    Some(((at / chunk) as u32, ((end - 1) / chunk) as u32))
}

impl Sparse {
    /// A reserved buffer of `size` bytes (on `chunk`, whole tiles) starting in `state`, with
    /// unordered access, nothing mapped. `None` below the tiled resources tier its class needs
    /// ([`Class::tier`]), for ray tracing's classes without `DARNER_PORTED_CORE_SPARSE`
    /// ([`sent`]), or where it cannot be made (said once): the caller makes the buffer whole.
    pub(crate) fn new(size: u64, chunk: u64, state: D3D12_RESOURCE_STATES, class: Class) -> Option<Arc<Sparse>> {
        let _timed = crate::makestall::begin(crate::makestall::Kind::SparseBuffer, size);
        let host = crate::host::host()?;
        let ported = sent(class);
        if ported {
            if ported_tier(&host.device) < class.tier() {
                return None;
            }
        } else if class.ray_tracing() || tier(&host.device) < class.tier() {
            return None;
        }
        Self::make(&host.device, size, chunk, state, class, ported, crate::cardledger::Kind::PieceChunks)
    }

    /// A reserved buffer of ray tracing's `class` for the in-place side of hardware ray tracing
    /// (`crate::hwrt`, `DARNER_HW_RT_RESERVED=1`), as [`Sparse::new`] makes one: its chunks
    /// from the heaps here, counted in the card ledger as `used`, mapped by every [`send`].
    /// `None` for another class, below tiled resources tier 1 or with the switches of
    /// [`hw_rt_tier`], or where it cannot be made: the caller makes the buffer whole.
    pub(crate) fn reserved(
        size: u64,
        chunk: u64,
        state: D3D12_RESOURCE_STATES,
        class: Class,
        used: crate::cardledger::Kind,
    ) -> Option<Arc<Sparse>> {
        let _timed = crate::makestall::begin(crate::makestall::Kind::SparseBuffer, size);
        let host = crate::host::host()?;
        if !class.ray_tracing() || hw_rt_tier(&host.device) < class.tier() {
            return None;
        }
        Self::make(&host.device, size, chunk, state, class, false, used)
    }

    /// The reserved buffer itself, registered: [`Sparse::new`]'s and [`Sparse::reserved`]'s.
    fn make(
        device: &ID3D12Device,
        size: u64,
        chunk: u64,
        state: D3D12_RESOURCE_STATES,
        class: Class,
        ported: bool,
        used: crate::cardledger::Kind,
    ) -> Option<Arc<Sparse>> {
        if chunk == 0 || !chunk.is_multiple_of(TILE) {
            return None;
        }
        let width = round_up_to_chunk(size, chunk)?;
        if width / chunk > u64::from(u32::MAX) {
            return None;
        }
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: width,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut made: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a buffer.
        let r = unsafe { device.CreateReservedResource(&raw const desc, state, None, &mut made) };
        let Some(resource) = r.as_ref().ok().and(made) else {
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| {
                tracing::warn!(error = ?r.err(), size, "sparse: a reserved buffer could not be made: made whole instead (said once)");
            });
            return None;
        };
        let id = {
            let mut r = registry();
            let id = r.next;
            r.next += 1;
            r.buffers.insert(id, Entry { resource: resource.clone(), chunk, width, class, ported, chunks: BTreeMap::new(), dead: false });
            id
        };
        BUFFERS[class as usize].fetch_add(1, Ordering::Relaxed);
        RESERVED[class as usize].fetch_add(width, Ordering::Relaxed);
        Some(Arc::new(Sparse { id, resource, width, chunk, class, ported, used }))
    }

    /// The buffer (its width the size asked for, on its chunk).
    pub(crate) fn resource(&self) -> &ID3D12Resource {
        &self.resource
    }

    /// A chunk's memory for this buffer: of `crate::heaps` for a ported-core buffer, else of
    /// the heaps here.
    fn piece(&self, device: &ID3D12Device) -> Option<Piece> {
        if self.ported {
            crate::heaps::tiles(device, crate::heaps::Kind::Card, self.class.pool(), self.chunk).map(Piece::Heaps)
        } else {
            tiles_as(device, self.chunk, self.used).map(Piece::Own)
        }
    }

    /// A span of the `len` bytes at `at` (from its start): every chunk they touch counts a user
    /// more, and one with no memory takes a piece of a heap now. `None` (counted, said once)
    /// where a piece cannot be had: nothing is taken. `None` too for bytes past its end (not
    /// reached: its users' ranges lie in it).
    pub(crate) fn span(self: &Arc<Self>, at: u64, len: u64) -> Option<Span> {
        let (first, last) = span_chunks(self.width, self.chunk, at, len)?;
        let host = crate::host::host()?;
        // Chunks with memory count a user more now; those without get their pieces with the
        // registry's lock let go: taking a piece may make a heap (`CreateHeap`, milliseconds,
        // far longer when the PC is short of RAM), and every submission's `send` and every
        // span and release of every thread wait on this lock. (After larp's pull request #615
        // as carried by DelusionFix, GPL-3.0-or-later.)
        let (present, missing) = {
            let mut r = registry();
            let entry = r.buffers.get_mut(&self.id)?;
            let (mut present, mut missing) = (Vec::new(), Vec::new());
            for c in first..=last {
                if let Some(k) = entry.chunks.get_mut(&c) {
                    if k.users == 0 && k.mapped {
                        idle_sub(self.class, self.chunk);
                    }
                    k.users += 1;
                    k.idle_at = None;
                    present.push(c);
                } else {
                    missing.push(c);
                }
            }
            (present, missing)
        };
        if missing.is_empty() {
            return Some(Span { sparse: self.clone(), first, last });
        }
        let mut taken: Vec<(u32, Piece)> = Vec::with_capacity(missing.len());
        for &c in &missing {
            match self.piece(&host.device) {
                Some(t) => taken.push((c, t)),
                None => {
                    // (The pieces taken go back with no lock of ours held, and those the
                    // present chunks gave up after the registry's.)
                    drop(taken);
                    let freed = {
                        let mut r = registry();
                        release_chunks(&mut r, self.id, present)
                    };
                    drop(freed);
                    REFUSED[self.class as usize].fetch_add(1, Ordering::Relaxed);
                    static SAID: std::sync::Once = std::sync::Once::new();
                    SAID.call_once(|| {
                        tracing::warn!(bytes = self.chunk, "sparse: no heap memory for a chunk of a reserved buffer: what would use it is refused (said once, counted)");
                    });
                    return None;
                }
            }
        }
        UNLOCKED[self.class as usize].fetch_add(taken.len() as u64, Ordering::Relaxed);
        // A chunk another thread gave memory meanwhile keeps that memory: the piece taken for it
        // here goes back after the lock.
        let mut spare: Vec<Piece> = Vec::new();
        {
            let mut r = registry();
            let Registry { buffers, to_map, .. } = &mut *r;
            let entry = buffers.get_mut(&self.id)?;
            for (c, tiles) in taken {
                if let Some(k) = entry.chunks.get_mut(&c) {
                    if k.users == 0 && k.mapped {
                        idle_sub(self.class, self.chunk);
                    }
                    k.users += 1;
                    k.idle_at = None;
                    spare.push(tiles);
                } else {
                    entry.chunks.insert(c, Chunk { users: 1, tiles, mapped: false, idle_at: None });
                    to_map.insert((self.id, c));
                    held_add(self.class, self.ported, self.chunk);
                }
            }
            if !to_map.is_empty() {
                PENDING.store(true, Ordering::Release);
            }
        }
        LOST[self.class as usize].fetch_add(spare.len() as u64, Ordering::Relaxed);
        drop(spare);
        Some(Span { sparse: self.clone(), first, last })
    }
}

impl Drop for Sparse {
    /// Its chunks that are not mapped give their pieces back now; those mapped are mapped to
    /// NULL at the next [`send`], and the buffer goes then. (No span of it is left: each holds
    /// it.) The pieces given back are dropped with the registry's lock let go, as in
    /// [`release`].
    fn drop(&mut self) {
        let (ended, freed) = {
            let mut r = registry();
            let Some(entry) = r.buffers.get_mut(&self.id) else { return };
            let (mapped, unmapped): (BTreeMap<u32, Chunk>, BTreeMap<u32, Chunk>) =
                std::mem::take(&mut entry.chunks).into_iter().partition(|(_, k)| k.mapped);
            entry.chunks = mapped;
            held_sub(self.class, self.ported, unmapped.len() as u64 * self.chunk);
            let ended = if entry.chunks.is_empty() {
                RESERVED[self.class as usize].fetch_sub(self.width, Ordering::Relaxed);
                BUFFERS[self.class as usize].fetch_sub(1, Ordering::Relaxed);
                r.buffers.remove(&self.id).map(|e| e.resource)
            } else {
                entry.dead = true;
                r.dead.push(self.id);
                PENDING.store(true, Ordering::Release);
                None
            };
            (ended, unmapped)
        };
        drop(freed);
        // (a submission running now may have used it)
        if let Some(resource) = ended {
            if self.ported {
                crate::host::retire(resource);
            } else {
                crate::host::retire_resource(resource);
            }
        }
    }
}

impl Span {
    /// Its chunks: the buffer's id, the first and the last.
    pub(crate) fn chunks(&self) -> (u64, u32, u32) {
        (self.sparse.id, self.first, self.last)
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        let freed = {
            let mut r = registry();
            release(&mut r, self.sparse.id, self.first, self.last)
        };
        // (with the registry's lock let go)
        drop(freed);
    }
}

/// Chunks `first` to `last` of buffer `id` count a user less (under [`SPARSE`]'s lock). One
/// left with none gives its piece back if it is not mapped (nothing on a queue maps it), else
/// stands idle from now. The pieces given back are returned, for the caller to drop once it
/// let the lock go: a piece's drop takes the heaps' lock and may release a heap. (After larp's
/// pull request #615 as carried by DelusionFix, GPL-3.0-or-later.)
#[must_use = "dropped after the registry's lock"]
fn release(r: &mut Registry, id: u64, first: u32, last: u32) -> Vec<Piece> {
    release_chunks(r, id, first..=last)
}

/// [`release`] of the chunks `chunks` of buffer `id`.
#[must_use = "dropped after the registry's lock"]
fn release_chunks(r: &mut Registry, id: u64, chunks: impl IntoIterator<Item = u32>) -> Vec<Piece> {
    let mut freed = Vec::new();
    let Registry { buffers, to_map, idle, .. } = r;
    let Some(entry) = buffers.get_mut(&id) else { return freed };
    let now = crate::host::now_us();
    for c in chunks {
        let Some(k) = entry.chunks.get_mut(&c) else { continue };
        k.users = k.users.saturating_sub(1);
        if k.users > 0 {
            continue;
        }
        if k.mapped {
            k.idle_at = Some(now);
            idle.push_back((now, id, c));
            IDLE[entry.class as usize].fetch_add(entry.chunk, Ordering::Relaxed);
            PENDING.store(true, Ordering::Release);
        } else {
            if let Some(k) = entry.chunks.remove(&c) {
                freed.push(k.tiles);
            }
            to_map.remove(&(id, c));
            held_sub(entry.class, entry.ported, entry.chunk);
        }
    }
    freed
}

/// A mapping to send: tiles of `resource` from `tile`, `tiles` of them, to a heap's tiles from
/// the second of `heap`, or to NULL.
struct Op {
    resource: ID3D12Resource,
    tile: u32,
    tiles: u32,
    heap: Option<(ID3D12Heap, u32)>,
}

/// What [`send`] is given: the host (its mappings through `crate::host::ported_core_pieces`
/// to the drawing queue) or the queue to map on.
pub(crate) enum To<'a> {
    Host(&'a crate::host::Host),
    Queue(&'a ID3D12CommandQueue),
}

/// What [`send`] takes: `&Host` or `&ID3D12CommandQueue`.
pub(crate) trait SendTo {
    fn to(&self) -> To<'_>;
}

impl SendTo for crate::host::Host {
    fn to(&self) -> To<'_> {
        To::Host(self)
    }
}

impl SendTo for ID3D12CommandQueue {
    fn to(&self) -> To<'_> {
        To::Queue(self)
    }
}

/// The buffers' queue operations, ahead of the lists of the submission being prepared: every
/// chunk idle for [`IDLE_US`], and every mapped chunk of a buffer that ended, mapped to NULL,
/// its piece going back once the submissions running now have finished (and an ended buffer
/// with it); every taken chunk mapped.
///
/// Given the host (`crate::host::ported_core_pieces`, under the submission lock): the mappings
/// go to the drawing queue through `ported_core_pieces::tiles_send`, and a send that maps a
/// chunk of the pieces' buffers is followed by `geometry_tiles_sent`. Given a queue: the
/// mappings go to it. True when a chunk of the pieces' buffers was mapped: copies into them
/// must wait for the mapping queue (module comment).
pub(crate) fn send<T: SendTo + ?Sized>(to: &T) -> bool {
    if !PENDING.load(Ordering::Acquire) {
        return false;
    }
    let now = crate::host::now_us();
    let (mut maps, mut unmaps) = (Vec::new(), Vec::new());
    // Whether a chunk of the pieces' buffers is among those mapped (module comment), and of a
    // ported-core one.
    let mut geometry = false;
    let mut ported_geometry = false;
    let mut back: Vec<Piece> = Vec::new();
    let mut ended: Vec<ID3D12Resource> = Vec::new();
    // Whether a chunk of a [`Sparse::reserved`] buffer is among those unmapped.
    let mut rt_unmaps = false;
    {
        let mut r = registry();
        let Registry { buffers, to_map, idle, dead, .. } = &mut *r;
        for (id, c) in std::mem::take(to_map) {
            let Some(e) = buffers.get_mut(&id) else { continue };
            let Some(k) = e.chunks.get_mut(&c) else { continue };
            if k.mapped {
                continue;
            }
            k.mapped = true;
            geometry |= e.class == Class::Geometry;
            ported_geometry |= e.class == Class::Geometry && e.ported;
            let tiles = (e.chunk / TILE) as u32;
            maps.push(Op { resource: e.resource.clone(), tile: c * tiles, tiles, heap: Some((k.tiles.heap().clone(), (k.tiles.at() / TILE) as u32)) });
            MAPPED[e.class as usize].fetch_add(1, Ordering::Relaxed);
            MAPS[e.class as usize].fetch_add(1, Ordering::Relaxed);
        }
        while let Some(&(at, id, c)) = idle.front() {
            if !idle_due(at, now) {
                break;
            }
            idle.pop_front();
            let Some(e) = buffers.get_mut(&id).filter(|e| !e.dead) else { continue };
            if !e.chunks.get(&c).is_some_and(|k| unmappable(k.mapped, k.users, k.idle_at, at)) {
                continue;
            }
            let Some(k) = e.chunks.remove(&c) else { continue };
            rt_unmaps |= e.class.ray_tracing() && !e.ported;
            let tiles = (e.chunk / TILE) as u32;
            unmaps.push(Op { resource: e.resource.clone(), tile: c * tiles, tiles, heap: None });
            back.push(k.tiles);
            idle_sub(e.class, e.chunk);
            let class = e.class as usize;
            MAPPED[class].fetch_sub(1, Ordering::Relaxed);
            UNMAPS[class].fetch_add(1, Ordering::Relaxed);
            held_sub(e.class, e.ported, e.chunk);
        }
        for id in std::mem::take(dead) {
            let Some(e) = buffers.remove(&id) else { continue };
            rt_unmaps |= e.class.ray_tracing() && !e.ported && !e.chunks.is_empty();
            let (tiles, class) = ((e.chunk / TILE) as u32, e.class as usize);
            for (c, k) in e.chunks {
                if k.users == 0 {
                    idle_sub(e.class, e.chunk);
                }
                unmaps.push(Op { resource: e.resource.clone(), tile: c * tiles, tiles, heap: None });
                back.push(k.tiles);
                MAPPED[class].fetch_sub(1, Ordering::Relaxed);
                UNMAPS[class].fetch_add(1, Ordering::Relaxed);
                held_sub(e.class, e.ported, e.chunk);
            }
            RESERVED[class].fetch_sub(e.width, Ordering::Relaxed);
            BUFFERS[class].fetch_sub(1, Ordering::Relaxed);
            ended.push(e.resource);
        }
        PENDING.store(!to_map.is_empty() || !idle.is_empty() || !dead.is_empty(), Ordering::Release);
    }
    match to.to() {
        To::Host(host) => {
            // (The port source's `Host::tiles_send`: mappings taken out behind what was sent
            // before, new ones marked for the second queue; and its `Host::geometry_tiles_sent`,
            // the pieces' fence. Darner's are in `crate::host::ported_core_pieces`.)
            if !unmaps.is_empty() {
                crate::host::ported_core_pieces::tiles_send(host, true, |queue| update(queue, &mut unmaps));
            }
            if !maps.is_empty() {
                crate::host::ported_core_pieces::tiles_send(host, false, |queue| update(queue, &mut maps));
            }
            if geometry {
                crate::host::ported_core_pieces::geometry_tiles_sent(host);
            }
        }
        To::Queue(queue) => {
            // (The in-place side's structure memory: its unmappings behind every submission
            // published so far, as the host's sends put them, on the host's queue, the one
            // `crate::host`'s `pieces_send` gives. Only its buffers are sent so: without
            // `DARNER_HW_RT_RESERVED` there are none.)
            let behind = if rt_unmaps { crate::host::host() } else { None };
            if !unmaps.is_empty()
                && let Some(host) = behind
            {
                crate::host::ported_core_pieces::tiles_send(host, true, |queue| update(queue, &mut unmaps));
            } else if !unmaps.is_empty() {
                update_on(queue, &mut unmaps, true);
            }
            if !maps.is_empty() {
                update_on(queue, &mut maps, false);
            }
            // A ported-core pieces' buffer mapped here: the ported core's copy queue waits for
            // its own fence, signalled on the drawing queue behind these mappings (where they
            // went when `queue` is the drawing queue, as `crate::host`'s `pieces_send` gives).
            if ported_geometry && let Some(host) = crate::host::host() {
                crate::host::ported_core_pieces::geometry_tiles_sent(host);
            }
        }
    }
    // The buffers before their pieces: no buffer left maps a piece given back.
    if !back.is_empty() || !ended.is_empty() {
        crate::host::retire((ended, back));
    }
    geometry
}

/// [`update`] on `queue` with the send marked for the second queue, then told
/// (`crate::host::tiles_mapped_on`). When unmapping, orders `queue` behind any
/// pending copy-queue writes first.
fn update_on(queue: &ID3D12CommandQueue, ops: &mut [Op], unmaps: bool) {
    if unmaps {
        crate::host::ported_core_upload::behind_copies(queue);
    }
    let cq = crate::host::compute_queue::to_queue(queue);
    update(queue, ops);
    drop(cq);
    crate::host::tiles_mapped_on(queue);
}

/// `ops` on `queue`: one `UpdateTileMappings` a buffer and heap (to NULL: a buffer).
fn update(queue: &ID3D12CommandQueue, ops: &mut [Op]) {
    let key = |o: &Op| (o.resource.as_raw() as usize, o.heap.as_ref().map_or(0, |h| h.0.as_raw() as usize));
    ops.sort_by_key(key);
    for group in ops.chunk_by(|a, b| key(a) == key(b)) {
        let coords: Vec<D3D12_TILED_RESOURCE_COORDINATE> =
            group.iter().map(|o| D3D12_TILED_RESOURCE_COORDINATE { X: o.tile, Y: 0, Z: 0, Subresource: 0 }).collect();
        let sizes: Vec<D3D12_TILE_REGION_SIZE> =
            group.iter().map(|o| D3D12_TILE_REGION_SIZE { NumTiles: o.tiles, UseBox: false.into(), ..Default::default() }).collect();
        let flags: Vec<D3D12_TILE_RANGE_FLAGS> =
            group.iter().map(|o| if o.heap.is_some() { D3D12_TILE_RANGE_FLAG_NONE } else { D3D12_TILE_RANGE_FLAG_NULL }).collect();
        let offsets: Vec<u32> = group.iter().map(|o| o.heap.as_ref().map_or(0, |h| h.1)).collect();
        let counts: Vec<u32> = group.iter().map(|o| o.tiles).collect();
        let n = group.len() as u32;
        // SAFETY: our queue, a live reserved buffer and heap; arrays of `n` each; the regions lie
        // in the buffer and the heap ranges in the heap (pieces of it).
        unsafe {
            queue.UpdateTileMappings(
                &group[0].resource,
                n,
                Some(coords.as_ptr()),
                Some(sizes.as_ptr()),
                group[0].heap.as_ref().map(|h| &h.0),
                n,
                Some(flags.as_ptr()),
                Some(offsets.as_ptr()),
                Some(counts.as_ptr()),
                D3D12_TILE_MAPPING_FLAG_NONE,
            );
        }
    }
}

// ---- the chunks' memory (buffers that are not ported-core ones) ----

/// A heap's bytes. A piece of one is whole tiles.
const HEAP: u64 = 64 << 20;

struct Heap {
    heap: ID3D12Heap,
    /// Free pieces: offset to length, none touching another.
    free: BTreeMap<u64, u64>,
    free_bytes: u64,
}

/// By number; `None`: released, the number free for the next heap made.
static HEAPS: Mutex<Vec<Option<Heap>>> = Mutex::new(Vec::new());

/// Heaps alive (for the counts).
static HEAPS_ALIVE: AtomicU64 = AtomicU64::new(0);

fn heaps() -> std::sync::MutexGuard<'static, Vec<Option<Heap>>> {
    HEAPS.lock().unwrap_or_else(|e| e.into_inner())
}

// SAFETY: D3D12 heaps are free-threaded.
unsafe impl Send for Heap {}

/// A piece of a heap of ours that tiles of a reserved buffer are mapped to. Counted in the card
/// ledger while held, and given back when dropped: its holder drops it only once no tile is
/// mapped to it and no submission that may use it is running (`crate::host::retire`).
pub(crate) struct Tiles {
    heap: ID3D12Heap,
    number: usize,
    at: u64,
    len: u64,
    /// The card ledger's kind it is counted as while held.
    used: crate::cardledger::Kind,
}

// SAFETY: D3D12 heaps are free-threaded.
unsafe impl Send for Tiles {}
// SAFETY: as above.
unsafe impl Sync for Tiles {}

impl Tiles {
    /// The heap it lies in.
    pub(crate) fn heap(&self) -> &ID3D12Heap {
        &self.heap
    }

    /// Its offset in the heap, in bytes (on a tile).
    pub(crate) fn at(&self) -> u64 {
        self.at
    }
}

// The tests: on a thread that asks for it, each piece's drop looks whether `SPARSE`'s lock is
// held, and counts the drops (first) and those under the lock (second).
#[cfg(test)]
thread_local! {
    static WATCH: std::cell::Cell<Option<(u32, u32)>> = const { std::cell::Cell::new(None) };
}

impl Drop for Tiles {
    fn drop(&mut self) {
        #[cfg(test)]
        if let Some((drops, held)) = WATCH.get() {
            // Held by this thread it stays held; held by another (a test beside) it is let go
            // within a moment.
            let began = std::time::Instant::now();
            let under = loop {
                match SPARSE.try_lock() {
                    Ok(_) | Err(std::sync::TryLockError::Poisoned(_)) => break false,
                    Err(std::sync::TryLockError::WouldBlock) if began.elapsed() < std::time::Duration::from_millis(500) => {
                        std::thread::yield_now();
                    }
                    Err(std::sync::TryLockError::WouldBlock) => break true,
                }
            };
            WATCH.set(Some((drops + 1, held + u32::from(under))));
        }
        crate::cardledger::unplace(crate::cardledger::Kind::PieceSpare, self.used, self.len);
        put_back(self.number, self.at, self.len);
    }
}

/// `len` bytes of the first free run that has them in `free`: its offset.
fn take_run(free: &mut BTreeMap<u64, u64>, len: u64) -> Option<u64> {
    let (&at, &run) = free.iter().find(|&(_, &run)| run >= len)?;
    free.remove(&at);
    if run > len {
        free.insert(at + len, run - len);
    }
    Some(at)
}

/// `[at, at + len)` free again in `free`, joined with its neighbours.
fn give_run(free: &mut BTreeMap<u64, u64>, mut at: u64, mut len: u64) {
    if let Some((&a, &run)) = free.range(..at).next_back()
        && a + run == at
    {
        free.remove(&a);
        at = a;
        len += run;
    }
    if let Some(&run) = free.get(&(at + len)) {
        free.remove(&(at + len));
        len += run;
    }
    free.insert(at, len);
}

/// A piece from the fullest heap that has room, so that pieces gather in few heaps.
fn take_from(heaps: &mut [Option<Heap>], len: u64) -> Option<(ID3D12Heap, usize, u64)> {
    let number = heaps
        .iter()
        .enumerate()
        .filter_map(|(i, h)| h.as_ref().filter(|h| h.free.values().any(|&run| run >= len)).map(|h| (i, h.free_bytes)))
        .min_by_key(|&(_, free)| free)?
        .0;
    let h = heaps[number].as_mut()?;
    let at = take_run(&mut h.free, len)?;
    h.free_bytes -= len;
    Some((h.heap.clone(), number, at))
}

/// A piece of `len` bytes (whole tiles, at most a heap) of a heap of ours in the card's memory;
/// `None` where no heap has room and none can be made.
pub(crate) fn tiles(device: &ID3D12Device, len: u64) -> Option<Tiles> {
    tiles_as(device, len, crate::cardledger::Kind::PieceChunks)
}

/// [`tiles`], counted in the card ledger as `used` while held (the pieces' chunks as
/// `PieceChunks`, the in-place structure memory's as `AccelStructure`).
fn tiles_as(device: &ID3D12Device, len: u64, used: crate::cardledger::Kind) -> Option<Tiles> {
    if len == 0 || !len.is_multiple_of(TILE) || len > HEAP {
        return None;
    }
    let taken = take_from(&mut heaps(), len);
    let (heap, number, at) = match taken {
        Some(t) => t,
        None => {
            // (made with no lock of the heaps held: a creation is a driver call)
            let made = make_heap(device)?;
            let mut hs = heaps();
            let number = hs.iter().position(Option::is_none).unwrap_or_else(|| {
                hs.push(None);
                hs.len() - 1
            });
            hs[number] = Some(Heap { heap: made, free: BTreeMap::from([(0, HEAP)]), free_bytes: HEAP });
            HEAPS_ALIVE.fetch_add(1, Ordering::Relaxed);
            take_from(&mut hs, len)?
        }
    };
    crate::cardledger::place(crate::cardledger::Kind::PieceSpare, used, len);
    Some(Tiles { heap, number, at, len, used })
}

fn make_heap(device: &ID3D12Device) -> Option<ID3D12Heap> {
    let _timed = crate::makestall::begin(crate::makestall::Kind::SparseHeap, HEAP);
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: HEAP,
        Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
    };
    let mut made: Option<ID3D12Heap> = None;
    // SAFETY: plain creation; the out pointer is ours.
    if let Err(e) = unsafe { device.CreateHeap::<ID3D12Heap>(&raw const desc, &raw mut made) } {
        tracing::warn!(error = %e, "sparse: no heap for chunks");
        return None;
    }
    let heap = made?;
    crate::cardledger::heap(&heap, crate::cardledger::Kind::PieceSpare);
    // (`DARNER_RESIDENCY_PRIORITY`: the card's heaps of buffers, high.)
    crate::host::prioritise(device, &heap);
    crate::host::name(&heap, || "the chunks of streamed buffers' pieces".into());
    Some(heap)
}

/// A piece is free again. A heap with all of it free is released, but for one spare kept empty
/// for the next chunks (released after the lock).
fn put_back(number: usize, at: u64, len: u64) {
    let gone = {
        let mut hs = heaps();
        let Some(h) = hs.get_mut(number).and_then(Option::as_mut) else { return };
        give_run(&mut h.free, at, len);
        h.free_bytes += len;
        let empty = h.free_bytes == HEAP;
        let spares = hs.iter().flatten().filter(|h| h.free_bytes == HEAP).count();
        if empty && spares > 1 {
            HEAPS_ALIVE.fetch_sub(1, Ordering::Relaxed);
            hs[number].take()
        } else {
            None
        }
    };
    drop(gone);
}

/// A class's counts for the ray-tracing report and the frame line of `crate::pieces`.
pub(crate) struct Counts {
    /// The device's tiled resources tier (0: none, or not asked yet); for ray tracing's
    /// classes, the tier ported-core buffers are made at.
    pub(crate) tier: i32,
    /// Reserved buffers alive, their bytes, bytes with memory (chunks taken or mapped), chunks
    /// mapped; heaps of chunks alive (the heaps here).
    pub(crate) buffers: u64,
    pub(crate) reserved: u64,
    pub(crate) held: u64,
    pub(crate) mapped: u64,
    pub(crate) heaps: u64,
    /// Since the start: buffers made whole in place of reserved ones, spans refused for want
    /// of heap memory.
    pub(crate) whole: u64,
    pub(crate) refused: u64,
    /// Since the last report: chunks mapped, unmapped.
    pub(crate) maps: u64,
    pub(crate) unmaps: u64,
    /// Since the last report: chunks given memory with the lock let go, and those of them
    /// another thread had given memory first (the piece taken went back).
    pub(crate) unlocked: u64,
    pub(crate) lost: u64,
}

/// Of `class`, without taking the counts since the last report: bytes with memory (chunks taken
/// or mapped), chunks mapped. ([`held_now`] gives a class's whole [`Held`].)
pub(crate) fn held(class: Class) -> (u64, u64) {
    (HELD[class as usize].load(Ordering::Relaxed), MAPPED[class as usize].load(Ordering::Relaxed))
}

/// [`Counts`] of `class` (the report takes those since the last).
pub(crate) fn counts(class: Class) -> Counts {
    let i = class as usize;
    let get = |a: &[AtomicU64; CLASSES]| a[i].load(Ordering::Relaxed);
    let tier = if class.ray_tracing() { &PORTED_TIER } else { &TIER };
    Counts {
        tier: tier.load(Ordering::Relaxed).max(0),
        buffers: get(&BUFFERS),
        reserved: get(&RESERVED),
        held: get(&HELD),
        mapped: get(&MAPPED),
        heaps: HEAPS_ALIVE.load(Ordering::Relaxed),
        whole: get(&WHOLE),
        refused: get(&REFUSED),
        maps: MAPS[i].swap(0, Ordering::Relaxed),
        unmaps: UNMAPS[i].swap(0, Ordering::Relaxed),
        unlocked: UNLOCKED[i].swap(0, Ordering::Relaxed),
        lost: LOST[i].swap(0, Ordering::Relaxed),
    }
}

#[cfg(test)]
mod span_tests {
    use super::{IDLE_US, idle_due, round_up_to_chunk, span_chunks, unmappable};

    /// The in-place side's chunks: a structure's range in a block of 64 KiB chunks, a pool
    /// range in 1 MiB ones, takes every chunk it touches and no other.
    #[test]
    fn a_range_takes_the_chunks_it_touches() {
        const BLOCK: u64 = 64 << 10;
        const POOL: u64 = 1 << 20;
        let width = 64 << 20;
        assert_eq!(span_chunks(width, BLOCK, 0, BLOCK), Some((0, 0)));
        assert_eq!(span_chunks(width, BLOCK, 0x1_0100, 0x200), Some((1, 1)));
        assert_eq!(span_chunks(width, BLOCK, BLOCK - 256, 512), Some((0, 1)));
        assert_eq!(span_chunks(width, BLOCK, 3 * BLOCK, 5 * BLOCK + 1), Some((3, 8)));
        assert_eq!(span_chunks(width, POOL, 16, 36 * 1000), Some((0, 0)));
        assert_eq!(span_chunks(width, POOL, POOL - 16, 32), Some((0, 1)));
        assert_eq!(span_chunks(width, POOL, width, 16), None);
    }

    /// A chunk is due for unmapping two seconds after its last user went, not before.
    #[test]
    fn a_chunk_is_unmapped_only_after_two_idle_seconds() {
        assert_eq!(IDLE_US, 2_000_000);
        assert!(!idle_due(1_000, 1_000));
        assert!(!idle_due(1_000, 1_000 + IDLE_US - 1));
        assert!(idle_due(1_000, 1_000 + IDLE_US));
        assert!(idle_due(1_000, 1_000 + 10 * IDLE_US));
    }

    /// A chunk in use, used again since it was queued idle, or never mapped is not unmapped.
    #[test]
    fn a_chunk_in_use_is_never_unmapped() {
        assert!(unmappable(true, 0, Some(7), 7));
        assert!(!unmappable(true, 1, Some(7), 7), "a user holds it");
        assert!(!unmappable(true, 0, None, 7), "in use again");
        assert!(!unmappable(true, 0, Some(9), 7), "used and let go again since: queued anew");
        assert!(!unmappable(false, 0, Some(7), 7), "its mapping was never sent");
    }

    #[test]
    fn rounds_nonempty_width_without_overflow() {
        assert_eq!(round_up_to_chunk(0, 4), Some(4));
        assert_eq!(round_up_to_chunk(4, 4), Some(4));
        assert_eq!(round_up_to_chunk(5, 4), Some(8));
        assert_eq!(round_up_to_chunk(u64::MAX, 4), None);
        assert_eq!(round_up_to_chunk(1, 0), None);
    }

    #[test]
    fn span_uses_one_byte_for_zero_length_and_clamps_to_width() {
        assert_eq!(span_chunks(16, 4, 3, 0), Some((0, 0)));
        assert_eq!(span_chunks(16, 4, 3, 2), Some((0, 1)));
        assert_eq!(span_chunks(16, 4, 12, 100), Some((3, 3)));
        assert_eq!(span_chunks(16, 4, 16, 1), None);
    }

    #[test]
    fn overflowing_span_end_saturates_at_buffer_end() {
        assert_eq!(span_chunks(16, 4, 15, u64::MAX), Some((3, 3)));
        assert_eq!(span_chunks(16, 4, 8, u64::MAX), Some((2, 3)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_are_taken_first_fit_and_joined_when_given_back() {
        let mut free = BTreeMap::from([(0, HEAP)]);
        let a = take_run(&mut free, 4 * TILE).unwrap();
        let b = take_run(&mut free, 2 * TILE).unwrap();
        let c = take_run(&mut free, TILE).unwrap();
        assert_eq!((a, b, c), (0, 4 * TILE, 6 * TILE));
        give_run(&mut free, b, 2 * TILE);
        // The hole is taken first by what fits in it.
        assert_eq!(take_run(&mut free, TILE), Some(4 * TILE));
        give_run(&mut free, 4 * TILE, TILE);
        give_run(&mut free, a, 4 * TILE);
        give_run(&mut free, c, TILE);
        assert_eq!(free, BTreeMap::from([(0, HEAP)]), "all joined again");
        assert_eq!(take_run(&mut free, HEAP + TILE), None);
    }

    /// With a host device: a reserved buffer of the pieces' class, a span over two chunks takes
    /// their memory, a span inside one of them shares it, and the chunks are mapped by a send.
    #[test]
    fn spans_take_chunks_and_a_send_maps_them() {
        let Some(host) = crate::host::host() else {
            eprintln!("no host device; skipped");
            return;
        };
        const CHUNK: u64 = 4 << 20;
        let Some(sparse) = Sparse::new(64 << 20, CHUNK, D3D12_RESOURCE_STATE_COMMON, Class::Geometry) else {
            eprintln!("no reserved buffer (tier {}); skipped", tier(&host.device));
            return;
        };
        let held = || {
            let r = registry();
            r.buffers.get(&sparse.id).map_or(0, |e| e.chunks.len())
        };
        let a = sparse.span(CHUNK - 256, 512).expect("two chunks");
        assert_eq!(a.chunks().1..=a.chunks().2, 0..=1);
        assert_eq!(held(), 2);
        let b = sparse.span(16, 16).expect("in the first chunk");
        assert_eq!(held(), 2, "the first chunk is shared");
        assert!(send(host.queue()), "a send maps the chunks of the pieces' class");
        assert!(!send(host.queue()), "nothing left to map");
        drop((a, b));
        // Mapped chunks with no user stand idle; they keep their memory until IDLE_US.
        assert_eq!(held(), 2);
        drop(sparse);
    }

    /// With a host device: the chunks a span's drop gives back (taken, not yet mapped) are
    /// dropped with the registry's lock let go, and so are those of a buffer dropped with
    /// chunks taken and no span (made here by hand: no path leaves one so).
    #[test]
    fn chunks_given_back_are_dropped_after_the_registry_lock() {
        let Some(host) = crate::host::host() else {
            eprintln!("no host device; skipped");
            return;
        };
        const CHUNK: u64 = 4 << 20;
        let Some(sparse) = Sparse::new(16 << 20, CHUNK, D3D12_RESOURCE_STATE_COMMON, Class::Geometry) else {
            eprintln!("no reserved buffer (tier {}); skipped", tier(&host.device));
            return;
        };
        WATCH.set(Some((0, 0)));
        let a = sparse.span(0, 2 * CHUNK).expect("two chunks");
        drop(a);
        assert_eq!(WATCH.get(), Some((2, 0)), "two pieces back, none under the lock");

        let tiles = super::tiles(&host.device, CHUNK).expect("a piece");
        HELD[Class::Geometry as usize].fetch_add(CHUNK, Ordering::Relaxed);
        registry()
            .buffers
            .get_mut(&sparse.id)
            .expect("alive")
            .chunks
            .insert(3, Chunk { users: 0, tiles: Piece::Own(tiles), mapped: false, idle_at: None });
        drop(sparse);
        assert_eq!(WATCH.get(), Some((3, 0)), "the buffer's piece back, not under the lock");
        WATCH.set(None);
    }
}
