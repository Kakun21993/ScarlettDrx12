//! Buffers of streamed memory on the card: pieces of the layer's own
//! buffers, named by addresses of the layer's. On with `DARNER_PIECES` (on
//! unless `=0`; its copies go up on the host's queue, `crate::host`'s
//! `pieces_send`) or with `DARNER_PORTED_CORE_PIECES=1` (its copies go up on
//! the copy queue, `crate::host::ported_core_pieces`); with neither the
//! range is never opened ([`open`]) and every entry returns at once.
//!
//! Ported from the port source; adapted: a buffer's host copy is announced
//! through [`set_hooks`] (`crate::shadow::wire_pieces`) and kept here as
//! well (`Shadow::pieces`, [`answer`]), the copies up are taken by [`take`]
//! as [`CopyUp`]s, the staged views hear of changes once the table's lock is
//! let go ([`after_lock`], with `DARNER_PORTED_CORE_PIECES=1`), and the
//! counters are kept in every build and logged by [`line`].
//!
//! **What the title does.** A buffer object (`rage_gpu_buffer`) holds its
//! CPU memory at +0x18 and the address the GPU reads at +0x38 (for bind & 4
//! a constant-view record made from it). The title's `gbuf_create_resource`
//! is the one writer of both for the buffers it creates and those placed in
//! a streamed resource; on the console the two are the same bytes. The
//! streaming allocator's arena (`crate::pager`) holds the system copy of
//! every streamed buffer: the bytes the loader read, final from the place
//! to the release (`crate::streamed`), and a vertex copy's bytes, written
//! at each of its fills.
//!
//! **What is done with it.** The front end replaces `gbuf_create_resource`
//! (`apps/darner` `pieces.rs`): a buffer whose memory lies in the arena
//! gets a piece here ([`make`]), its +0x18 stays the system copy and its
//! +0x38 is the piece's address, and the title's readers of +0x38 as a GPU
//! address (the root view setters, the ray-tracing geometry, its views and
//! resource objects, made from it by the title's own callers) name the
//! piece. Its readers of +0x18 as one are rewritten to read +0x38.
//!
//! - **The address.** A range the front end reserves beside the arena at
//!   start-up, by the same call, and never backs with memory ([`open`]): a
//!   piece's address is a number under the title's 40 bits, held wherever
//!   the title and the layer hold a title address (views, records, the
//!   raw-view directory), told apart by a range test ([`holds`]), and a CPU
//!   access through one faults at once. Each [`LARGE`] bytes of the range
//!   is a slot: a large buffer's, or one of an own buffer's.
//! - **The buffers.** Large buffers: buffers on the card of [`LARGE`]
//!   bytes (one raw-view section, `crate::memory`), which shaders may write
//!   (the compute graph's constants are written by programs), made as they
//!   are needed; pieces take their first [`LARGE`] - [`TAIL`] bytes, so a
//!   read rounded up past a piece at the end (a constant view's size to
//!   256, the packed indices' estimate) stays inside the buffer. A piece
//!   over half of one gets a committed buffer of its own, of its size and
//!   the tail.
//! - **A large buffer's memory** is where its pieces lie. The buffer is a
//!   reserved one (`crate::sparse`, class `Geometry`), its memory mapped in
//!   chunks of [`CHUNK`]: a piece holds the chunks it lies on from its
//!   making until its space is free again, and a chunk no piece holds is
//!   unmapped after the reserved buffers' idle time. So the card holds the
//!   pieces' bytes on [`CHUNK`], not [`LARGE`] bytes a buffer: a drive as a
//!   Series S had 611 MB of pieces in four large buffers, 1,024 MB. Pieces
//!   are placed first fit, which keeps them low and the chunks few. Where
//!   the host cannot do it (`crate::sparse` has from which tier and why)
//!   the buffer is committed whole.
//! - **A piece** is a range of one: on 256 bytes (a constant view's
//!   alignment), its length the buffer's count times stride rounded up to
//!   256. Free space per large buffer: a first-fit list in 256-byte units,
//!   searched through its runs' size classes ([`FreeRuns`]).
//! - **Bytes up.** At the making the system copy's bytes are read into
//!   upload memory on the making thread (a placed buffer's are final then);
//!   a vertex copy's go up again at each fill ([`filled`]). The copies go
//!   ahead of the next host submission's lists, which run behind them
//!   ([`take`]: `Host::pieces_send` on the host's queue, or the copy queue
//!   of `crate::host::ported_core_pieces`). Upload bytes waiting are
//!   bounded ([`MOST`]): a making past the bound waits for a submission to
//!   take them, at most a second. The table's lock protects the table:
//!   upload memory, the card buffers and a reserved buffer's chunks are made
//!   with no lock held and installed under the lock afterwards ([`upload`],
//!   [`room`]), and a submission's [`take`] with nothing to take does not
//!   take the lock (after the port source's pull request #615 as carried by
//!   DelusionFix, GPL-3.0-or-later).
//! - **A piece lives as long as its buffer object.** It is made where the
//!   title makes the object's resource (`gbuf_create_resource`) and
//!   released where the title ends it: `gbuf_release`, which every buffer
//!   class's destructor reaches while the object has memory or a resource,
//!   and which the title also calls on an object it will make again
//!   ([`ended`], told by the front end's detour). Some placed objects the
//!   title never ends: their headers are file data in a chunk, gone when
//!   the chunk is used again.
//!   Those are released
//!   with the system copy: every piece whose system range meets memory the
//!   streaming allocator takes back, a block or a small page's slots
//!   (`crate::pager`, [`released`]), whatever the memory was handed out
//!   for. A released piece's space, and an own buffer's slots, are free
//!   again once the host submissions started before the release have
//!   finished. The title releases memory and waits for no GPU work, and
//!   nothing of its ties a release to the lists that name the buffer:
//!   a list it recorded before a release and sends after the rest reads
//!   what the space holds by then, as the console's card reads memory the
//!   title has freed.
//! - **Several buffer objects over the same bytes.** The title makes more
//!   than one buffer object over one range, or over a part of another's (a
//!   geometry's vertex buffer and its meshlet descriptors' buffers; the
//!   instance lists of map data, each a part of the data another object
//!   holds). Each object has a piece of its own, with the bytes as they
//!   are at its making: nothing is concluded from two objects' addresses
//!   meeting, as nothing tells whether the earlier one is still the
//!   title's. The title's CPU code writes no placed buffer's bytes after
//!   the load, so the copies are equal; a program's write through one
//!   object is not seen through another (the compute graph's constants,
//!   the one place the title does that, name their source's piece:
//!   [`alias_source`]). The makings over bytes a live piece has are
//!   counted, with those bytes.
//! - **Found** by address (a bind; the layer's reads, [`system`],
//!   [`buffer_at`]), by system range (the release, the fills) and by buffer
//!   object (the compute graph's constants, [`alias_source`]).
//!
//! **A bind.** Each large or own buffer is announced at its making and at
//! its end ([`Hooks`]), so that one host copy, owned by the card and never
//! refreshed, answers its slots' addresses (`crate::shadow`'s copies of
//! pieces); the same buffer's `Shadow::pieces` is kept here per slot and
//! `crate::shadow` `found` answers an address in the range with it
//! ([`answer`]) where it asks this module first, so every path that
//! reaches the card through a title address serves pieces with no change.
//! Shader writes declared into one mark the piece ([`gpu_written`]): it is
//! the GPU's from then on, and nothing is copied back.
//!
//! **Where the layer itself reads or writes memory at an address it was
//! given**, a piece's address is not memory. A read goes to the piece's
//! system copy ([`readable`]), counted when a program was declared to
//! write the piece; a write is refused and counted ([`refused`]); none is
//! expected. A copy to or from a piece is made on the card (`crate::list`
//! `copy_owned`).
//!
//! The counts are logged once a second ([`line`]), with the title's
//! premises the design rests on.

// (Parts are read only by one of the two front ends.)
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

use crate::shadow::Shadow;

/// A large buffer's bytes, and a slot of the address range.
pub(crate) const LARGE: u64 = 256 << 20;
/// The bytes at the end of every buffer no piece takes.
const TAIL: u64 = 1 << 20;
/// A piece's alignment and unit.
const UNIT: u64 = 256;
/// The units of a large buffer pieces may take.
const UNITS: u32 = ((LARGE - TAIL) / UNIT) as u32;
/// A piece over this many bytes gets a buffer of its own.
const OWN: u64 = LARGE / 2;
/// The bytes of a large buffer that get their memory together: large enough
/// that the pieces made and released each frame map and unmap few of them
/// (a mapping is an operation on the graphics queue, which the copy queue
/// then waits for: `Host::copies_behind_tiles`), small against what a
/// buffer holds.
const CHUNK: u64 = 4 << 20;
/// Upload memory is cut from buffers of this size; a request over
/// [`OWN_UPLOAD`] gets a buffer of its own.
const UPLOAD: u64 = 32 << 20;
const OWN_UPLOAD: u64 = 8 << 20;
/// The most upload bytes that wait for a submission before a making waits.
const MOST: u64 = 256 << 20;
/// The arena's bytes one entry of the index by system copy stands for.
const REACH: usize = 1 << 16;

/// Whether pieces are on with their copies sent on the host's queue
/// (`DARNER_PIECES`, read once; on unless `=0`).
pub fn on() -> bool {
    #[cfg(test)]
    if TEST_ON.load(Relaxed) {
        return true;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("DARNER_PIECES").is_none_or(|v| v != "0");
        if on {
            tracing::info!("pieces: streamed buffers get pieces of the layer's own card buffers (DARNER_PIECES=1)");
        }
        on
    })
}

/// The tests turn the switch on without the environment.
#[cfg(test)]
static TEST_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Merge note: the port source sends the pieces' copies on a copy queue of its own
/// ahead of each host submission (`Host::pieces_send`, [`take`]), with the
/// copy queue behind the tile mappings (`Host::copies_behind_tiles`). Darner
/// has that relay with `DARNER_PORTED_CORE_PIECES=1` (and
/// `DARNER_PORTED_CORE_UPLOAD=1`; `crate::host::ported_core_pieces`); the
/// staged views and the caches hear the table's changes with it
/// ([`after_lock`]).
fn sent_on() -> bool {
    crate::host::ported_core_pieces::on()
}

/// Whether the range opens: some relay sends the pieces' copies up ([`on`]
/// on the host's queue, [`sent_on`] on the copy queue). Without one no
/// piece's bytes would ever reach the card: the range is never opened,
/// [`holds`] is false for every address and every buffer stays served from
/// title memory.
fn opens() -> bool {
    on() || sent_on()
}

/// The reserved range: start and length (0 before [`open`]).
static RANGE: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// The address range `[base, base + len)` was reserved for pieces (by the
/// front end, beside the arena, before the title runs).
pub fn open(base: usize, len: usize) {
    if !opens() {
        tracing::info!(
            base = format_args!("{base:#x}"),
            "pieces: not opened, their copies' sends are off (DARNER_PIECES=0, and DARNER_PORTED_CORE_PIECES=1 with DARNER_PORTED_CORE_UPLOAD=1 not set); streamed buffers are served from title memory"
        );
        return;
    }
    // Host copies find the buffers from their making on.
    crate::shadow::wire_pieces();
    let slots = len as u64 / LARGE;
    RANGE[0].store(base as u64, Relaxed);
    RANGE[1].store(slots * LARGE, Relaxed);
    *SHADOWS.write().unwrap_or_else(|e| e.into_inner()) = vec![None; slots as usize];
    {
        let mut g = state();
        let mut s = State::new(base as u64, slots as u32);
        s.marks = true;
        // (The table before it, if any, goes with its objects.)
        for b in &WITH_PIECE {
            b.store(0, Ordering::Release);
        }
        *g = Some(s);
        TAKEABLE.store(false, Ordering::Release);
        NEXT_REST.store(u64::MAX, Ordering::Release);
    }
    tracing::debug!(
        base = format_args!("{base:#x}"),
        len = format_args!("{:#x}", slots * LARGE),
        slots,
        "pieces: buffers of streamed memory are named by addresses in this range"
    );
}

/// The address range could not be reserved: no buffer gets a piece (said).
pub fn not_reserved(len: usize) {
    if !opens() {
        return;
    }
    tracing::warn!(
        len = format_args!("{len:#x}"),
        "pieces: their address range could not be reserved; streamed buffers are served from title memory"
    );
}

/// Whether `[at, at + len)` starts in the range of pieces' addresses.
#[inline]
pub fn holds(at: u64, len: u64) -> bool {
    let _ = len;
    in_range(at, RANGE[0].load(Relaxed), RANGE[1].load(Relaxed))
}

#[inline]
fn in_range(at: u64, base: u64, size: u64) -> bool {
    at.wrapping_sub(base) < size
}

/// The classes of buffer objects a piece is counted by: the vtables of a
/// buffer placed in a streamed resource (`gbuf_place_from_resource`) and of
/// a vertex buffer (`gbuf_vertex_buffer_create`; in the arena, a vertex
/// copy's). Set by the front end before the title runs.
static OBJECT_CLASSES: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];

pub fn classes(placed: usize, vertex: usize) {
    OBJECT_CLASSES[0].store(placed, Relaxed);
    OBJECT_CLASSES[1].store(vertex, Relaxed);
}

/// A piece's kind, by its buffer object's class; for the line only.
/// The class of placed buffers is also that of the title's plain buffer
/// objects whose bind has no vertex, index or constant bit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Placed = 0,
    VertexCopy = 1,
    Other = 2,
}

const KINDS: [&str; 3] = ["placed", "vertex copy", "other"];

fn kind_of(vtable: usize) -> Kind {
    if vtable != 0 && vtable == OBJECT_CLASSES[0].load(Relaxed) {
        Kind::Placed
    } else if vtable != 0 && vtable == OBJECT_CLASSES[1].load(Relaxed) {
        Kind::VertexCopy
    } else {
        Kind::Other
    }
}

/// What the wiring hears of the pieces' buffers. All optional; the default
/// hears nothing. Called with the pieces' lock held: a hook must not call
/// into this module.
#[derive(Clone, Copy, Default)]
pub(crate) struct Hooks {
    /// A buffer of pieces was made over the addresses `[start, start +
    /// size)` of its slots: one host copy owned by the card (no CPU side,
    /// never refreshed, its writes never landed) over that range is
    /// `resource` (the port source: `Shadow::pieces` and
    /// `descriptor::stage::changed`; here kept too: [`SHADOWS`],
    /// [`after_lock`]).
    pub(crate) made: Option<fn(start: u64, size: u64, resource: &ID3D12Resource)>,
    /// A buffer of its own ended: its slots' addresses `[start, start +
    /// size)` answer no more (the submissions started before its piece's
    /// release have finished). Large buffers live to the end.
    pub(crate) ended: Option<fn(start: u64, size: u64)>,
    /// The piece `[start, end)` was released: the views made of it end
    /// (the port source: `descriptor::stage::left`; here too with
    /// `DARNER_PORTED_CORE_PIECES=1`, [`State::release_at`]).
    pub(crate) left: Option<fn(start: u64, end: u64)>,
}

static HOOKS: RwLock<Hooks> = RwLock::new(Hooks { made: None, ended: None, left: None });

/// Installs what the wiring hears (replaces any earlier set).
pub(crate) fn set_hooks(h: Hooks) {
    *HOOKS.write().unwrap_or_else(|e| e.into_inner()) = h;
}

fn hooks() -> Hooks {
    *HOOKS.read().unwrap_or_else(|e| e.into_inner())
}

struct Piece {
    /// Which making this is (a copy queued for an older one is dropped).
    id: u64,
    /// The slot of its buffer, its offset there and its bytes (on 256).
    slot: u32,
    offset: u64,
    len: u64,
    /// The system copy: the buffer object's memory, and the bytes it uses
    /// (count x stride).
    system: usize,
    used: usize,
    object: usize,
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    bind: u16,
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    kind: Kind,
    /// A program was declared to write it.
    written: bool,
    /// The chunks of its buffer it lies on, where the buffer is a reserved
    /// one: they keep their memory while this is held.
    span: Option<crate::sparse::Span>,
    /// A lookup or a bind was answered from it (diagnostics).
    #[cfg(feature = "diagnostics")]
    bound: bool,
}

impl Piece {
    fn meets(&self, a: usize, b: usize) -> bool {
        self.system < b && a < self.system + self.used.max(1)
    }
}

/// A buffer of pieces: a large one (its free units) or one of its own.
struct Buffer {
    /// The card buffer (`None` only in the tests, which make none).
    resource: Option<ID3D12Resource>,
    /// Its bytes and the slots it takes.
    size: u64,
    slots: u32,
    /// A large buffer's free units.
    free: Option<FreeRuns>,
    /// A large buffer that is a reserved one: its memory follows its
    /// pieces' spans.
    sparse: Option<Arc<crate::sparse::Sparse>>,
}

/// Size classes of free runs: class `c` holds runs of `2^c` to `2^(c+1) - 1`
/// units, the last any longer ([`UNITS`] is below `2^20`).
const RUN_CLASSES: usize = 21;

/// A large buffer's free units: the runs by first unit, and the same runs by
/// size class, so that the first run (lowest unit) of at least `n` units is
/// found without walking every run under [`STATE`]. The run found is the one
/// a first-fit walk of `at` gives: placement is unchanged, only the search.
/// (After the port source's pull request #615 as carried by DelusionFix,
/// GPL-3.0-or-later.)
struct FreeRuns {
    /// First unit -> units, apart.
    at: BTreeMap<u32, u32>,
    /// By class: the first units of its runs.
    by_class: [BTreeSet<u32>; RUN_CLASSES],
    /// Bit `c`: class `c` holds a run.
    held: u32,
}

impl FreeRuns {
    /// `units` units, all free.
    fn full(units: u32) -> FreeRuns {
        let mut f = FreeRuns { at: BTreeMap::new(), by_class: std::array::from_fn(|_| BTreeSet::new()), held: 0 };
        if units > 0 {
            f.add(0, units);
        }
        f
    }

    fn class(n: u32) -> usize {
        (n.max(1).ilog2() as usize).min(RUN_CLASSES - 1)
    }

    fn add(&mut self, first: u32, n: u32) {
        self.at.insert(first, n);
        let c = FreeRuns::class(n);
        self.by_class[c].insert(first);
        self.held |= 1 << c;
    }

    fn remove(&mut self, first: u32, n: u32) {
        self.at.remove(&first);
        let c = FreeRuns::class(n);
        self.by_class[c].remove(&first);
        if self.by_class[c].is_empty() {
            self.held &= !(1 << c);
        }
    }

    /// `n` units from the first free run that has them (lowest first unit).
    fn take(&mut self, n: u32) -> Option<u32> {
        if n == 0 {
            // (As a first-fit walk: the first run, left as it is.)
            return self.at.keys().next().copied();
        }
        let low = FreeRuns::class(n);
        let classes = self.held & (u32::MAX << low);
        if classes == 0 {
            return None;
        }
        // Every run of a class above `low` has at least `2^(low+1) > n`
        // units: such a class's first run is its candidate.
        let mut best: Option<u32> = None;
        let mut above = classes & !(1 << low);
        while above != 0 {
            let c = above.trailing_zeros() as usize;
            above &= above - 1;
            if let Some(&first) = self.by_class[c].first() {
                best = Some(best.map_or(first, |b| b.min(first)));
            }
        }
        // In class `low` a run may be shorter than `n`: its runs below the
        // best so far are looked at in order.
        if classes & (1 << low) != 0 {
            let below = match best {
                Some(limit) => self.by_class[low].range(..limit),
                None => self.by_class[low].range(..),
            };
            let mut looked = 0;
            for &first in below {
                looked += 1;
                if self.at.get(&first).is_some_and(|&len| len >= n) {
                    best = Some(first);
                    break;
                }
            }
            add(RUNS_LOOKED, looked);
        }
        let first = best?;
        let len = *self.at.get(&first)?;
        self.remove(first, len);
        if len > n {
            self.add(first + n, len - n);
        }
        add(RUNS_INDEXED, 1);
        Some(first)
    }

    /// Units `[first, first + n)` free again, joined with their neighbours.
    fn give(&mut self, mut first: u32, mut n: u32) {
        if let Some((&a, &len)) = self.at.range(..first).next_back()
            && a + len == first
        {
            self.remove(a, len);
            first = a;
            n += len;
        }
        if let Some(&len) = self.at.get(&(first + n)) {
            self.remove(first + n, len);
            n += len;
        }
        self.add(first, n);
    }
}

/// What waits for the submissions started at a release to finish.
enum Rest {
    /// Units of a large buffer, with the chunks the piece held: a list
    /// started before the release may still read them.
    Units(u32, u32, u32, Option<crate::sparse::Span>),
    /// An own buffer's slots, and the piece's bytes.
    Own(u32, u64),
}

/// The pieces' memory as the once-a-second line of
/// `crate::host::ported_core_pieces` tells it ([`memory_figures`]): counts
/// kept beside the table behind [`STATE`], in every build, so the line takes
/// no lock. 0 pieces alive, 1 their bytes (on 256), 2 bytes of released
/// pieces waiting for the submissions started at their release, 3 large
/// buffers, 4 own buffers, 5 their bytes.
static MEMORY: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

fn memory_add(i: usize, n: u64) {
    MEMORY[i].fetch_add(n, Relaxed);
}

fn memory_sub(i: usize, n: u64) {
    let _ = MEMORY[i].fetch_update(Relaxed, Relaxed, |v| Some(v.saturating_sub(n)));
}

/// The pieces' memory now: what the frame line of
/// `crate::host::ported_core_pieces` tells beside the reserved buffers' and
/// the heaps' figures.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct Memory {
    pub(crate) live: u64,
    pub(crate) live_bytes: u64,
    pub(crate) resting_bytes: u64,
    pub(crate) large: u64,
    pub(crate) own: u64,
    pub(crate) own_bytes: u64,
}

/// [`Memory`] from the counts, with no lock (`crate::host::ported_core_pieces`).
pub(crate) fn memory_figures() -> Memory {
    let m: [u64; 6] = std::array::from_fn(|i| MEMORY[i].load(Relaxed));
    Memory { live: m[0], live_bytes: m[1], resting_bytes: m[2], large: m[3], own: m[4], own_bytes: m[5] }
}

struct Upload {
    buffer: ID3D12Resource,
    data: *mut u8,
    used: u64,
}

/// Objects removed from `State` while it settles ([`State::settle`]) to be
/// dropped after the table's lock is let go (and handed to `darner-reaper`
/// on the submit path: `crate::host::reap_now`).
#[allow(dead_code)]
enum SettledDrop {
    Span(crate::sparse::Span),
    Buffer(Buffer),
}
// SAFETY: `ID3D12Resource`, `Sparse`, and `Span` are free-threaded / Send.
unsafe impl Send for SettledDrop {}

/// A copy up for the submission about to start: `len` bytes from `offset`
/// of the upload buffer `from` to `at` of the pieces' buffer `to` (the port
/// source's `crate::host::CopyUp` of class `Pieces`).
pub(crate) struct CopyUp {
    pub(crate) from: ID3D12Resource,
    pub(crate) offset: u64,
    pub(crate) to: ID3D12Resource,
    pub(crate) at: u64,
    pub(crate) len: u64,
}

struct State {
    /// The range: its start and its slots.
    base: u64,
    /// By first slot.
    buffers: BTreeMap<u32, Buffer>,
    /// Slots taken, by any buffer.
    taken: Vec<bool>,
    /// By address.
    pieces: BTreeMap<u64, Piece>,
    /// By each [`REACH`] bytes of the arena its system copy meets (pieces'
    /// system ranges may meet each other's).
    by_system: crate::host::FastMap<usize, Vec<u64>>,
    /// A buffer object's piece.
    by_object: crate::host::FastMap<usize, u64>,
    resting: VecDeque<(u64, Rest)>,
    /// Slots a buffer ever took (a buffer made over one of them again may be
    /// named by views made for the buffer before: [`State::moved`]).
    used: Vec<bool>,
    /// What the views and caches hear once the table's lock is let go
    /// ([`after_lock`]): the piece addresses `[start, end)` whose host copy
    /// is another from now on (an own buffer let go, a buffer made over
    /// slots, with whether a buffer had one of them before) ...
    moved: Vec<(u64, u64, bool)>,
    /// ... and the piece addresses (address, bytes) whose space is free for
    /// other pieces from now on: what was kept of the bytes there (the
    /// hardware ray tracing's decoded and checked index buffers) is not
    /// theirs any more.
    freed: Vec<(u64, u64)>,
    /// Copies waiting for the next submission, and their bytes.
    copies: Vec<CopyUp>,
    bytes: u64,
    upload: Option<Upload>,
    next_id: u64,
    large_made: u64,
    own_made: u64,
    /// Whether its objects are counted in [`WITH_PIECE`]: the table behind
    /// [`STATE`] (not the tests' own tables).
    marks: bool,
    /// The tests: no card buffer is made.
    #[cfg(test)]
    no_card: bool,
}
// SAFETY: D3D12 objects are free-threaded; the upload mapping is written
// only by the thread that cut its range.
unsafe impl Send for State {}

static STATE: Mutex<Option<State>> = Mutex::new(None);
/// Signalled when a submission took what waited.
static DRAINED: Condvar = Condvar::new();

/// Whether [`take`] has something to take: copies waiting or upload bytes
/// counted (`State::copies`, `State::bytes`). Set under [`STATE`] by every
/// path that adds either, cleared under it by [`take`] as it takes them;
/// read without it. (After the port source's pull request #615 as carried by
/// DelusionFix, GPL-3.0-or-later.)
static TAKEABLE: AtomicBool = AtomicBool::new(false);
/// The submission the oldest resting space waits for (`State::resting`'s
/// front; `u64::MAX`: none), stored under [`STATE`] wherever `resting`
/// changes; read without it.
static NEXT_REST: AtomicU64 = AtomicU64::new(u64::MAX);

/// Buckets of [`WITH_PIECE`].
const OBJECT_BUCKETS: usize = 1 << 12;

/// Objects that may have a piece, read with no lock by the paths that ask
/// about an object which mostly has none ([`make`] outside streamed memory,
/// [`ended`], [`alias_source`]): per bucket of objects' addresses
/// ([`object_bucket`]), how many keys of `State::by_object` fall in it. 0: no
/// object of the bucket has a piece; more: one may (the lock is taken, as
/// before). (After the port source's pull request #615 as carried by DelusionFix,
/// GPL-3.0-or-later, which keeps a set of the objects behind a lock of its
/// own.)
///
/// Exact in the "has a piece" direction: a bucket changes only under
/// [`STATE`], in the same hold as the `by_object` change it counts (added
/// with the insertion in `State::put`, before [`make`] gives the piece's
/// address back; taken away with the removal in `State::release_at`), so the
/// buckets' values, in each one's order of changes, are `by_object`'s counts
/// as the lock saw them one hold after another. An object is asked about only
/// after the [`make`] that gave it its piece returned (the title ends or
/// aliases an object it has been given), so that addition happens before the
/// read, which sees it or a later value; a later value of 0 means the piece
/// was released since. The answer is what the lock would have given at some
/// moment between the piece's making and the read.
static WITH_PIECE: [AtomicU32; OBJECT_BUCKETS] = [const { AtomicU32::new(0) }; OBJECT_BUCKETS];

fn object_bucket(object: usize) -> usize {
    ((object as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - OBJECT_BUCKETS.trailing_zeros())) as usize
}

/// Whether `object` may have a piece ([`WITH_PIECE`]); false is exact. A
/// false answer is counted (the lock not taken).
fn may_have_piece(object: usize) -> bool {
    let may = WITH_PIECE[object_bucket(object)].load(Ordering::Acquire) != 0;
    if !may {
        add(FAST_REJECTS, 1);
    }
    may
}

fn state() -> std::sync::MutexGuard<'static, Option<State>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The host copy object of each slot (an own buffer's in each of its
/// slots), read at every bind without the table's lock ([`answer`]). Kept
/// for the table behind [`STATE`] only.
static SHADOWS: RwLock<Vec<Option<Arc<Shadow>>>> = RwLock::new(Vec::new());

fn slot_of(address: u64) -> u32 {
    ((address - RANGE[0].load(Relaxed)) / LARGE) as u32
}

impl State {
    /// Whether the views and caches are told of this table's changes
    /// ([`State::moved`], [`State::freed`]): the tests' own tables keep them
    /// (to be looked at); the table behind [`STATE`] with
    /// `DARNER_PORTED_CORE_PIECES=1`, which tells them ([`after_lock`]).
    fn tells(&self) -> bool {
        !self.marks || sent_on()
    }

    /// What waits to be told once the table's lock is let go ([`after_lock`]).
    fn told(&mut self) -> Told {
        Told { moved: std::mem::take(&mut self.moved), freed: std::mem::take(&mut self.freed) }
    }

    fn new(base: u64, slots: u32) -> State {
        State {
            base,
            buffers: BTreeMap::new(),
            taken: vec![false; slots as usize],
            pieces: BTreeMap::new(),
            by_system: crate::host::FastMap::default(),
            by_object: crate::host::FastMap::default(),
            resting: VecDeque::new(),
            used: Vec::new(),
            moved: Vec::new(),
            freed: Vec::new(),
            copies: Vec::new(),
            bytes: 0,
            upload: None,
            next_id: 0,
            large_made: 0,
            own_made: 0,
            marks: false,
            #[cfg(test)]
            no_card: false,
        }
    }

    fn slot_address(&self, slot: u32) -> u64 {
        self.base + u64::from(slot) * LARGE
    }

    /// The piece holding `address`.
    fn at(&self, address: u64) -> Option<(&u64, &Piece)> {
        self.pieces.range(..=address).next_back().filter(|(a, p)| address < **a + p.len.max(UNIT))
    }

    /// Live pieces whose system range meets `[a, b)`, by address.
    fn meeting(&self, a: usize, b: usize) -> Vec<u64> {
        let mut found = Vec::new();
        for part in a / REACH..=(b.max(a + 1) - 1) / REACH {
            let Some(there) = self.by_system.get(&part) else { continue };
            found.extend(there.iter().copied().filter(|address| self.pieces.get(address).is_some_and(|p| p.meets(a, b))));
        }
        found.sort_unstable();
        found.dedup();
        found
    }

    /// What waited for submissions that have now finished is free again.
    /// Returns the buffers and spans let go, for the caller to drop outside
    /// [`STATE`].
    fn settle(&mut self) -> Vec<SettledDrop> {
        let dropped = self.settle_upto(crate::host::submissions().1);
        self.note_next_rest();
        dropped
    }

    /// What waited for submissions up to `finished` is free again (the
    /// buffers and spans let go returned, as [`State::settle`]).
    fn settle_upto(&mut self, finished: u64) -> Vec<SettledDrop> {
        let mut dropped = Vec::new();
        while self.resting.front().is_some_and(|r| r.0 <= finished) {
            let Some((_, rest)) = self.resting.pop_front() else { break };
            add(SETTLED, 1);
            match rest {
                Rest::Units(slot, first, n, span) => {
                    if self.marks {
                        memory_sub(2, u64::from(n) * UNIT);
                    }
                    if let Some(free) = self.buffers.get_mut(&slot).and_then(|b| b.free.as_mut()) {
                        free.give(first, n);
                    }
                    if self.tells() {
                        let at = self.slot_address(slot) + u64::from(first) * UNIT;
                        self.freed.push((at, u64::from(n) * UNIT));
                    }
                    if let Some(span) = span {
                        dropped.push(SettledDrop::Span(span));
                    }
                }
                Rest::Own(slot, len) => {
                    if self.marks {
                        memory_sub(2, len);
                    }
                    if let Some(b) = self.buffers.remove(&slot) {
                        if self.marks {
                            memory_sub(4, 1);
                            memory_sub(5, b.size);
                        }
                        {
                            let mut shadows = self.marks.then(|| SHADOWS.write().unwrap_or_else(|e| e.into_inner()));
                            for s in slot..slot + b.slots {
                                self.taken[s as usize] = false;
                                if let Some(e) = shadows.as_mut().and_then(|v| v.get_mut(s as usize)) {
                                    *e = None;
                                }
                            }
                        }
                        if let Some(f) = hooks().ended {
                            f(self.slot_address(slot), b.size);
                        }
                        if self.marks {
                            crate::table_buffers::rows::buffer_ended(slot, b.slots);
                        }
                        // Views made there answer no more (the port source's
                        // `descriptor::stage::changed`, here: [`after_lock`]).
                        if self.tells() {
                            let start = self.slot_address(slot);
                            let end = start + u64::from(b.slots) * LARGE;
                            self.moved.push((start, end, true));
                            self.freed.push((start, end - start));
                        }
                        // Lists not yet run that still hold the buffer keep
                        // it; dropped outside `STATE`.
                        dropped.push(SettledDrop::Buffer(b));
                    }
                }
            }
        }
        dropped
    }

    /// [`NEXT_REST`] from `resting` (the table behind [`STATE`] only: the
    /// tests' own tables leave it alone).
    fn note_next_rest(&self) {
        NEXT_REST.store(self.resting.front().map_or(u64::MAX, |r| r.0), Ordering::Release);
    }

    /// The first run of `n` free slots.
    fn free_slots(&self, n: u32) -> Option<u32> {
        let mut run = 0;
        for (i, &t) in self.taken.iter().enumerate() {
            run = if t { 0 } else { run + 1 };
            if run == n {
                return Some(i as u32 + 1 - n);
            }
        }
        None
    }

    /// Whether new buffers are made on the card (not in the tests' tables).
    fn makes_card_buffers(&self) -> bool {
        #[cfg(test)]
        {
            !self.no_card
        }
        #[cfg(not(test))]
        {
            true
        }
    }

    /// What a piece of `len` bytes needs, taken now under the table's lock:
    /// units of a large buffer that has them (first fit, lowest slot first),
    /// else the slots of a new buffer, to be made with the lock let go
    /// ([`room`]). `None` (counted) where no slot is free.
    fn plan(&mut self, len: u64) -> Option<Plan> {
        let (slots, size, large) = if len > OWN {
            let size = (len + TAIL).next_multiple_of(1 << 16);
            (size.div_ceil(LARGE) as u32, size, false)
        } else {
            if let Some(units) = self.take_units_anywhere((len / UNIT) as u32) {
                return Some(Plan::Units(units));
            }
            (1, LARGE, true)
        };
        let Some(slot) = self.free_slots(slots) else {
            add(NO_SLOT, 1);
            said_once(&SAID_SLOTS, "pieces: their address range is full; buffers made from now on are served from title memory (said once; counted)");
            return None;
        };
        for s in slot..slot + slots {
            self.taken[s as usize] = true;
        }
        Some(Plan::Make { slot, slots, start: self.slot_address(slot), size, large, card: self.makes_card_buffers() })
    }

    /// `n` units of the first large buffer that has them: its slot, the
    /// first unit, and the buffer's reserved buffer if it is one.
    fn take_units_anywhere(&mut self, n: u32) -> Option<(u32, u32, Option<Arc<crate::sparse::Sparse>>)> {
        self.buffers.iter_mut().find_map(|(&slot, b)| {
            let first = b.free.as_mut()?.take(n)?;
            Some((slot, first, b.sparse.clone()))
        })
    }

    /// The slots a [`Plan::Make`] took are free again (the buffer could not
    /// be made).
    fn unplan(&mut self, slot: u32, slots: u32) {
        for s in slot..slot + slots {
            if let Some(t) = self.taken.get_mut(s as usize) {
                *t = false;
            }
        }
    }

    /// A buffer made for a [`Plan::Make`] takes its slots, announced over
    /// their addresses; `large` with all its units free.
    fn install(&mut self, slot: u32, slots: u32, size: u64, large: bool, made: Card) {
        let (resource, sparse) = made;
        if let (Some(f), Some(r)) = (hooks().made, &resource) {
            f(self.slot_address(slot), size, r);
        }
        let start = self.slot_address(slot);
        if let (true, Some(r)) = (self.marks, &resource) {
            crate::table_buffers::rows::buffer_made(slot, slots, size, r);
            // Its host copy over its slots' addresses ([`answer`]).
            let shadow = Arc::new(Shadow::pieces(r.clone(), start, size));
            let mut shadows = SHADOWS.write().unwrap_or_else(|e| e.into_inner());
            for s in slot..slot + slots {
                if let Some(e) = shadows.get_mut(s as usize) {
                    *e = Some(shadow.clone());
                }
            }
        }
        if self.used.len() < self.taken.len() {
            self.used.resize(self.taken.len(), false);
        }
        let mut again = false;
        for s in slot..slot + slots {
            if let Some(u) = self.used.get_mut(s as usize) {
                again |= std::mem::replace(u, true);
            }
        }
        // Views made there answer no more (the port source's
        // `descriptor::stage::changed`, here: [`after_lock`]). Over slots no
        // buffer had before no view was made that answered: told, not
        // looked for.
        if self.tells() {
            self.moved.push((start, start + u64::from(slots) * LARGE, again));
        }
        let free = large.then(|| FreeRuns::full(UNITS));
        self.buffers.insert(slot, Buffer { resource, size, slots, free, sparse });
        if large {
            self.large_made += 1;
            add(LARGE_MADE, 1);
            if self.marks {
                memory_add(3, 1);
            }
        } else {
            self.own_made += 1;
            add(OWN_MADE, 1);
            if self.marks {
                memory_add(4, 1);
                memory_add(5, size);
            }
        }
    }

    /// Units `[first, first + n)` of the large buffer at `slot` free again
    /// (no piece took them).
    fn give_units(&mut self, slot: u32, first: u32, n: u32) {
        if let Some(free) = self.buffers.get_mut(&slot).and_then(|b| b.free.as_mut()) {
            free.give(first, n);
        }
    }

    /// A new piece of `len` bytes (on 256) for `object`'s `used` bytes at
    /// `system`: its address and id, or `None` (counted) without room. Any
    /// buffer it needs is made under whatever holds `self` (the tests, and
    /// the host test under the pieces' lock); [`make`] finds its room with
    /// the lock let go instead.
    fn insert(&mut self, object: usize, kind: Kind, system: usize, used: usize, len: u64, bind: u16) -> Option<(u64, u64)> {
        let Some(room) = room(self, len) else {
            add(REFUSED, 1);
            return None;
        };
        Some(self.put(object, kind, system, used, len, bind, room))
    }

    /// The piece of [`State::insert`] in the room `room` found for it.
    #[allow(clippy::too_many_arguments)]
    fn put(&mut self, object: usize, kind: Kind, system: usize, used: usize, len: u64, bind: u16, room: Room) -> (u64, u64) {
        let (slot, offset, span) = room;
        let address = self.slot_address(slot) + offset;
        self.next_id += 1;
        let id = self.next_id;
        self.pieces.insert(
            address,
            Piece {
                id,
                slot,
                offset,
                len,
                system,
                used,
                object,
                bind,
                kind,
                written: false,
                span,
                #[cfg(feature = "diagnostics")]
                bound: false,
            },
        );
        for part in system / REACH..=(system + used.max(1) - 1) / REACH {
            self.by_system.entry(part).or_default().push(address);
        }
        if self.by_object.insert(object, address).is_none() && self.marks {
            WITH_PIECE[object_bucket(object)].fetch_add(1, Ordering::Release);
        }
        if self.marks {
            memory_add(0, 1);
            memory_add(1, len);
        }
        (address, id)
    }

    /// The piece at `address` is released: its space rests until the
    /// submissions the title made up to now have finished ([`rest_number`]),
    /// and the views made of it end ([`Hooks::left`]; with
    /// `DARNER_PORTED_CORE_PIECES=1` `crate::descriptor::stage::left`).
    fn release(&mut self, address: u64) {
        self.release_at(address, rest_number());
        self.note_next_rest();
    }

    /// [`State::release`], with `started` the newest submission begun.
    fn release_at(&mut self, address: u64, started: u64) {
        let Some(p) = self.pieces.remove(&address) else { return };
        if let Some(f) = hooks().left {
            f(address, address + p.len.max(1));
        }
        if self.marks {
            crate::table_buffers::rows::piece_left(address);
            if sent_on() {
                crate::descriptor::stage::left(address, address + p.len.max(1));
            }
            memory_sub(0, 1);
            memory_sub(1, p.len);
            memory_add(2, p.len);
        }
        for part in p.system / REACH..=(p.system + p.used.max(1) - 1) / REACH {
            if let Some(there) = self.by_system.get_mut(&part) {
                there.retain(|&a| a != address);
                if there.is_empty() {
                    self.by_system.remove(&part);
                }
            }
        }
        if self.by_object.get(&p.object) == Some(&address) {
            self.by_object.remove(&p.object);
            if self.marks {
                WITH_PIECE[object_bucket(p.object)].fetch_sub(1, Ordering::Release);
            }
        }
        let own = self.buffers.get(&p.slot).is_some_and(|b| b.free.is_none());
        let rest =
            if own { Rest::Own(p.slot, p.len) } else { Rest::Units(p.slot, (p.offset / UNIT) as u32, (p.len / UNIT) as u32, p.span) };
        self.resting.push_back((started, rest));
    }

    /// `len` bytes of upload memory, cut from the current upload buffer, or
    /// what must be made first. `made`, memory made for an earlier `Want`
    /// of the same `len`: a buffer of its own is taken; an upload buffer
    /// replaces the current one only if that still lacks room. What is not
    /// used any more (the made buffer, or the one it replaced) is handed
    /// back, to be let go after the lock.
    fn cut(&mut self, len: u64, made: Option<Made>) -> Result<(Cut, Option<Made>), Want> {
        if len > OWN_UPLOAD {
            return match made {
                Some(Made::Own(buffer, data)) => Ok(((buffer, 0, data), None)),
                _ => Err(Want::Own(len)),
            };
        }
        let len16 = len.next_multiple_of(16);
        let spare = if self.upload.as_ref().is_none_or(|a| a.used + len16 > UPLOAD) {
            match made {
                Some(Made::Upload(a)) => self.upload.replace(a).map(Made::Upload),
                _ => return Err(Want::Upload),
            }
        } else {
            made
        };
        let a = self.upload.as_mut().ok_or(Want::Upload)?;
        let at = a.used;
        a.used += len16;
        // SAFETY: inside the upload buffer's mapping (`UPLOAD` bytes).
        Ok(((a.buffer.clone(), at, unsafe { a.data.add(at as usize) }), spare))
    }
}

/// The submission a released piece's space waits for: the newest the title
/// made. The host numbers them as it begins them, and with submissions sent
/// by a thread of ours (`crate::queue::queued`) those the title made that
/// the host has not begun get the next numbers: a list of one of them may
/// name the piece, and its space is not another piece's, nor its bytes
/// written over by that piece's copy (sent ahead of the next submission,
/// which may be that one), until it has run. (`crate::host::retire` counts
/// them so; the port source begins a submission at the title's call.)
fn rest_number() -> u64 {
    crate::host::submissions().0 + crate::queue::queued()
}

/// What the views and caches hear of the table's changes ([`State::told`]).
#[derive(Default)]
struct Told {
    moved: Vec<(u64, u64, bool)>,
    freed: Vec<(u64, u64)>,
}

/// Tells the views and caches what changed ([`State::moved`],
/// [`State::freed`]), with the table's lock let go: their own locks are
/// taken while a making of theirs finds a host copy here. Called by
/// [`make`], before the piece it made is the title's: a piece's space is
/// given out again only there. With `DARNER_PORTED_CORE_PIECES=1` only
/// (the table keeps nothing to tell without it: [`State::tells`]).
fn after_lock(told: Told) {
    if !sent_on() {
        return;
    }
    for (start, end, look) in told.moved {
        // The recordings of input buffers rest on what `crate::shadow::find`
        // answers (`crate::ported_core_record`); the pass over the buffer
        // views shaders pick by index hears the range (`crate::ported_core_desc`).
        crate::ported_core_record::told();
        crate::descriptor::stage::changed(start, end);
        // A host slot made from the same record words would go on showing
        // the old buffer (or nothing): made again at its next use.
        if look {
            let n = crate::descriptor::make_again_in(start, end);
            add(VIEWS_AGAIN, n as u64);
        }
    }
    if !told.freed.is_empty() {
        crate::hwrt::title_memory_freed_many(&told.freed);
    }
}

/// A new buffer's card buffer and, for a large one that is a reserved one,
/// its reserved buffer (both `None` in the tests' tables).
type Card = (Option<ID3D12Resource>, Option<Arc<crate::sparse::Sparse>>);

/// Room for a piece: its slot and offset, and the chunks it holds of a
/// reserved buffer.
type Room = (u32, u64, Option<crate::sparse::Span>);

/// What a piece needs ([`State::plan`]).
enum Plan {
    /// Units of a large buffer, taken: its slot, the first unit, its
    /// reserved buffer (whose chunks are still to be held).
    Units((u32, u32, Option<Arc<crate::sparse::Sparse>>)),
    /// Slots `[slot, slot + slots)` at `start`, taken, for a new buffer of
    /// `size` bytes still to be made (`card`: on the card; not in the tests'
    /// tables).
    Make { slot: u32, slots: u32, start: u64, size: u64, large: bool, card: bool },
}

/// Where [`room`] finds the table: the pieces' lock, taken for each step and
/// let go between them ([`Locked`]), or a table its caller holds.
trait Table {
    fn with<R>(&mut self, f: impl FnOnce(&mut State) -> R) -> Option<R>;
}

impl Table for State {
    fn with<R>(&mut self, f: impl FnOnce(&mut State) -> R) -> Option<R> {
        Some(f(self))
    }
}

/// The table behind [`STATE`], locked for each step alone.
struct Locked;

impl Table for Locked {
    fn with<R>(&mut self, f: impl FnOnce(&mut State) -> R) -> Option<R> {
        state().as_mut().map(f)
    }
}

/// Room for a piece of `len` bytes (on 256). The table's lock is held only
/// to take units or slots ([`State::plan`]) and to install what was made:
/// the card buffer of a new buffer (`CreateReservedResource` or
/// `CreateCommittedResource`) and the chunks of a reserved one
/// (`crate::sparse::Sparse::span`, which may make a heap) are made with no
/// lock of ours held. A creation takes milliseconds, far longer when the PC
/// is short of RAM, and every submission's [`take`] waited for it on this
/// lock before. (After the port source's pull request #615 as carried by DelusionFix,
/// GPL-3.0-or-later.)
///
/// Two threads that both found no room each make a large buffer. The second
/// to install it is counted (lost the race) and its buffer KEPT as room for
/// later pieces, as the reference does; its piece takes the first fit among
/// all large buffers, so that pieces stay low (on one thread that is always
/// the new buffer, as before). `None` (counted) where no slot is free, no
/// buffer can be made, or the card has no memory for a chunk.
fn room(t: &mut impl Table, len: u64) -> Option<Room> {
    let n = (len / UNIT) as u32;
    let (slot, first, sparse) = match t.with(|s| s.plan(len))?? {
        Plan::Units(units) => units,
        Plan::Make { slot, slots, start, size, large, card } => {
            let made = if card { card_buffer(start, size, large) } else { Some((None, None)) };
            let Some(made) = made else {
                t.with(|s| s.unplan(slot, slots));
                add(NO_BUFFER, 1);
                said_once(&SAID_BUFFER, "pieces: no buffer on the card for more pieces; buffers made from now on are served from title memory (said once; counted)");
                return None;
            };
            if card {
                add(UNLOCKED_MADE, 1);
            }
            if !large {
                t.with(|s| s.install(slot, slots, size, false, made))?;
                return Some((slot, 0, None));
            }
            let units = t.with(|s| {
                s.install(slot, slots, size, true, made);
                s.take_units_anywhere(n)
            })??;
            if units.0 != slot {
                add(RACE_KEPT, 1);
            }
            units
        }
    };
    let offset = u64::from(first) * UNIT;
    let span = match sparse {
        Some(sparse) => match sparse.span(offset, len) {
            Some(span) => Some(span),
            None => {
                t.with(|s| s.give_units(slot, first, n));
                add(NO_BUFFER, 1);
                return None;
            }
        },
        None => None,
    };
    Some((slot, offset, span))
}

/// The card buffer of a new buffer of pieces at `start`: a large one is a
/// reserved one where the host can (module comment), else committed whole.
/// Called with no lock of ours held ([`room`]).
fn card_buffer(start: u64, size: u64, large: bool) -> Option<Card> {
    let host = crate::host::host()?;
    let sparse = if large {
        let sparse = crate::sparse::Sparse::new(
            size,
            CHUNK,
            windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATE_COMMON,
            crate::sparse::Class::Geometry,
        );
        if sparse.is_none() {
            crate::sparse::whole(crate::sparse::Class::Geometry);
        }
        sparse
    } else {
        None
    };
    let resource = match &sparse {
        Some(s) => {
            crate::host::note_buffer("streamed geometry's pieces, reserved", s.resource(), size);
            s.resource().clone()
        }
        None => {
            // (A new committed buffer is zeroed.)
            let b = host.uav_buffer_now(size)?;
            crate::cardledger::retag(&b, crate::cardledger::Kind::PieceChunks);
            b
        }
    };
    crate::host::name(&resource, || format!("pieces {start:#x}+{size:#x}, {}", if large { "large" } else { "a piece's own" }));
    Some((Some(resource), sparse))
}

/// Upload memory a cut lacks ([`State::cut`]): a buffer of its own of that
/// many bytes, or a new upload buffer.
enum Want {
    Own(u64),
    Upload,
}

/// Upload memory made for a [`Want`], with no lock held ([`make_upload`]).
enum Made {
    Own(ID3D12Resource, *mut u8),
    Upload(Upload),
}

/// A cut of upload memory: the buffer, the offset in it, where the CPU
/// writes the bytes.
type Cut = (ID3D12Resource, u64, *mut u8);

/// The upload memory `want` asks for. Called with no lock held: a creation
/// is a driver call.
fn make_upload(want: Want) -> Option<Made> {
    let host = crate::host::host()?;
    Some(match want {
        Want::Own(len) => {
            let (buffer, data) = host.upload_buffer_own(len)?;
            Made::Own(buffer, data)
        }
        Want::Upload => {
            let (buffer, data) = host.upload_buffer_own(UPLOAD)?;
            crate::host::name(&buffer, || "the pieces' upload memory".into());
            Made::Upload(Upload { buffer, data, used: 0 })
        }
    })
}

/// `len` bytes of upload memory: the buffer, the offset in it, where the
/// CPU writes them. `STATE` protects the table only: memory to be made is
/// made with the lock let go ([`make_upload`]), so that a submission's
/// [`take`] is not held up by a creation; then the lock is taken again and
/// the cut made with the new memory, which replaces the current buffer only
/// if that still lacks room (the spare is let go after the lock).
fn upload(len: u64) -> Option<Cut> {
    let want = {
        let mut g = state();
        match g.as_mut()?.cut(len, None) {
            Ok((cut, _)) => return Some(cut),
            Err(want) => want,
        }
    };
    let made = make_upload(want)?;
    let mut g = state();
    let (cut, spare) = g.as_mut()?.cut(len, Some(made)).ok()?;
    drop(g);
    drop(spare);
    Some(cut)
}

/// `n` units from the first free run that has them: the plain first-fit walk
/// [`FreeRuns`] replaced, kept as the tests' reference.
#[cfg(test)]
fn take_units(free: &mut BTreeMap<u32, u32>, n: u32) -> Option<u32> {
    let (&first, &len) = free.iter().find(|&(_, &len)| len >= n)?;
    free.remove(&first);
    if len > n {
        free.insert(first + n, len - n);
    }
    Some(first)
}

/// Units `[first, first + n)` free again, joined with their neighbours (the
/// tests' reference, as [`take_units`]).
#[cfg(test)]
fn give(free: &mut BTreeMap<u32, u32>, mut first: u32, mut n: u32) {
    if let Some((&a, &len)) = free.range(..first).next_back()
        && a + len == first
    {
        free.remove(&a);
        first = a;
        n += len;
    }
    if let Some(&len) = free.get(&(first + n)) {
        free.remove(&(first + n));
        n += len;
    }
    free.insert(first, n);
}

static SAID_SLOTS: std::sync::Once = std::sync::Once::new();
static SAID_BUFFER: std::sync::Once = std::sync::Once::new();
static SAID_UPLOAD: std::sync::Once = std::sync::Once::new();

fn said_once(once: &'static std::sync::Once, text: &'static str) {
    once.call_once(|| tracing::warn!("{text}"));
}

/// The title creates buffer object `object` (its vtable `vtable`, bind
/// `bind`) over `len` bytes of memory at `system` (`gbuf_create_resource`,
/// replaced by the front end). Memory in the arena gets a piece: its address, which the object's +0x38 holds from now on, its
/// bytes as they are now on their way up. None for memory outside the
/// arena, and (counted) when the card or the range has no room: the buffer
/// is then served from title memory as any other.
pub fn make(object: usize, vtable: usize, system: usize, len: usize, bind: u16) -> Option<u64> {
    if RANGE[1].load(Relaxed) == 0 {
        return None;
    }
    if !in_streamed(system, len.max(1)) {
        // The object was made before, over memory in the arena, and not
        // ended since: that piece is not its any more. (Mostly it has none:
        // answered with no lock, [`WITH_PIECE`].)
        if may_have_piece(object)
            && let Some(s) = state().as_mut()
            && let Some(old) = s.by_object.get(&object).copied()
        {
            s.release(old);
            add(REMADE, 1);
        }
        return None;
    }
    // Read from the stream window over it (`DARNER_STREAM_WINDOWS=1`): no
    // piece; a piece the object had is not its any more.
    if crate::streamwin::binds(system, len) {
        if may_have_piece(object)
            && let Some(s) = state().as_mut()
            && let Some(old) = s.by_object.get(&object).copied()
        {
            s.release(old);
            add(REMADE, 1);
        }
        return None;
    }
    let _zone = darner_tracy::zone!("pieces: made");
    let began = std::time::Instant::now();
    let kind = kind_of(vtable);
    let plen = (len as u64).max(1).next_multiple_of(UNIT);
    let settled = {
        let mut g = state();
        let s = g.as_mut()?;
        let settled = s.settle();
        // The same object made again with no end between: its piece is
        // not the title's any more.
        if let Some(&old) = s.by_object.get(&object) {
            s.release(old);
            add(REMADE, 1);
        }
        let meeting = s.meeting(system, system + len.max(1));
        if !meeting.is_empty() {
            add(OVER_LIVE, 1);
            let twice: usize = meeting
                .iter()
                .filter_map(|a| s.pieces.get(a))
                .map(|p| (system + len).min(p.system + p.used).saturating_sub(system.max(p.system)))
                .max()
                .unwrap_or(0);
            add(OVER_BYTES, twice as u64);
            #[cfg(feature = "diagnostics")]
            for old in &meeting {
                if let Some(p) = s.pieces.get(old) {
                    made_over(*old, p, s.next_id, object, vtable, system, len, bind);
                }
            }
        }
        settled
    };
    if !settled.is_empty() {
        crate::host::reap_now(0, settled);
    }
    // (Found with the lock let go while anything is made: [`room`].)
    let Some(room) = room(&mut Locked, plen) else {
        add(REFUSED, 1);
        return None;
    };
    let (address, id, told) = {
        let mut g = state();
        let s = g.as_mut()?;
        // The object made again on another thread meanwhile (not expected):
        // the last making's piece is the object's.
        if let Some(&old) = s.by_object.get(&object) {
            s.release(old);
            add(REMADE, 1);
        }
        let (address, id) = s.put(object, kind, system, len, plen, bind, room);
        (address, id, s.told())
    };
    // Before the piece is the title's: no view of it, nor what is kept of
    // its space's bytes, is the space's last piece's.
    after_lock(told);
    add(MADE + kind as usize, 1);
    #[cfg(feature = "diagnostics")]
    made_bind(bind, kind, vtable);
    go_up(address, id, system, len, 0);
    add(MADE_BYTES, len as u64);
    add(MADE_US, began.elapsed().as_micros() as u64);
    Some(address)
}

/// The piece made at `address` was not used after all (the title's
/// creation failed after it): released at once.
pub fn unmade(address: u64) {
    if let Some(s) = state().as_mut() {
        s.release(address);
    }
}

/// The title ends buffer object `object`, whose memory is at `system`
/// (`gbuf_release`, before it runs): its piece is released. An object in
/// the arena with no piece is counted (one refused a piece, or one over a
/// piece's address: the compute graph's).
pub fn ended(object: usize, system: usize) {
    if RANGE[1].load(Relaxed) == 0 {
        return;
    }
    // (One with no piece is answered with no lock: [`WITH_PIECE`].)
    if !may_have_piece(object) {
        if in_streamed(system, 1) {
            add(ENDED_NO_PIECE, 1);
        }
        return;
    }
    let mut g = state();
    let Some(s) = g.as_mut() else { return };
    match s.by_object.get(&object).copied() {
        Some(address) => {
            s.release(address);
            add(ENDED, 1);
        }
        None if in_streamed(system, 1) => add(ENDED_NO_PIECE, 1),
        None => {}
    }
}

/// `len` bytes of the system copy at `system` go up to `at` bytes into the
/// piece `id` at `address`, queued for the next submission; dropped if the
/// piece is gone by then.
fn go_up(address: u64, id: u64, system: usize, len: usize, at: u64) {
    if len == 0 {
        return;
    }
    wait_for_room(len as u64);
    let Some((buffer, offset, data)) = upload(len as u64) else {
        add(NO_UPLOAD, 1);
        said_once(&SAID_UPLOAD, "pieces: no upload memory; a piece's bytes did not go up (said once; counted)");
        release_room(len as u64);
        return;
    };
    // SAFETY: the upload memory cut for these `len` bytes.
    let into = unsafe { std::slice::from_raw_parts_mut(data, len) };
    if !crate::host::read_into(system as *const u8, into) {
        add(UNREADABLE, 1);
    }
    let mut g = state();
    let Some(s) = g.as_mut() else { return };
    let Some((to, offset_in)) =
        s.pieces.get(&address).filter(|p| p.id == id).and_then(|p| Some((s.buffers.get(&p.slot)?.resource.clone()?, p.offset)))
    else {
        s.bytes = s.bytes.saturating_sub(len as u64);
        return;
    };
    s.copies.push(CopyUp { from: buffer, offset, to, at: offset_in + at, len: len as u64 });
    TAKEABLE.store(true, Ordering::Release);
}

/// Whether `len` more upload bytes over `bytes` waiting pass the bound (one
/// making alone always may).
fn over_bound(bytes: u64, len: u64) -> bool {
    bytes > 0 && bytes + len > MOST
}

/// Waits, if upload bytes over the bound wait for a submission, until one
/// took them (at most a second, counted); then counts `len` with them.
fn wait_for_room(len: u64) {
    let mut g = state();
    let busy = |g: &Option<State>| g.as_ref().is_some_and(|s| over_bound(s.bytes, len));
    if busy(&g) {
        add(WAITS, 1);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while busy(&g) {
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                add(WAIT_TIMEOUTS, 1);
                break;
            }
            g = DRAINED.wait_timeout(g, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
    if let Some(s) = g.as_mut() {
        s.bytes += len;
        TAKEABLE.store(true, Ordering::Release);
    }
}

fn release_room(len: u64) {
    if let Some(s) = state().as_mut() {
        s.bytes = s.bytes.saturating_sub(len);
    }
}

/// The copies waiting for the submission about to start, to be sent ahead of
/// its lists (`Host::pieces_send` on the queue they run on, or
/// `crate::host::ported_core_pieces` on the copy queue), behind the mappings of
/// `crate::sparse::send` (on a copy queue it would have to wait for those
/// where `send` said so). The caller keeps
/// each source and destination alive until the copies have run
/// (`crate::host::retire`). Empty while pieces are off.
///
/// With nothing to take and no resting space due it returns without the
/// table's lock ([`TAKEABLE`], [`NEXT_REST`]), so that a submission does
/// not wait for a making that holds it. (After the port source's pull request #615 as
/// carried by DelusionFix, GPL-3.0-or-later.) An early return cannot strand
/// a copy: [`go_up`] pushes it and sets `TAKEABLE` (release) in one
/// critical section, before [`make`] or [`filled`] returns to the title;
/// the title submits a list naming the piece only after that, and the
/// handing of that submission to this thread orders the store before this
/// load (acquire), so the load reads `true` or a later value, and a later
/// `false` is only stored by a `take` that took the copy under the lock. A
/// copy pushed concurrently, not ordered before the submission, goes with
/// the next submission's `take`, as it would had it lost the race for the
/// lock. A stale `NEXT_REST` only delays settling to the next submission
/// (makings settle too).
pub(crate) fn take() -> Vec<CopyUp> {
    if !TAKEABLE.load(Ordering::Acquire) && NEXT_REST.load(Ordering::Acquire) > crate::host::submissions().1 {
        return Vec::new();
    }
    let mut g = state();
    let Some(s) = g.as_mut() else { return Vec::new() };
    let settled = s.settle();
    let copies = std::mem::take(&mut s.copies);
    let had = s.bytes;
    s.bytes = 0;
    TAKEABLE.store(false, Ordering::Release);
    drop(g);
    if !settled.is_empty() {
        crate::host::reap_now(0, settled);
    }
    if had != 0 {
        DRAINED.notify_all();
    }
    copies
}

/// The title finished writing a vertex copy whose vertex buffer uses `len`
/// bytes at `system` (`crate::streamed::filled`, or the front end's pager
/// detour): those bytes of its pieces go up again.
pub fn filled(system: usize, len: usize) {
    if RANGE[1].load(Relaxed) == 0 || len == 0 {
        return;
    }
    let found: Vec<(u64, u64, usize, usize, u64)> = {
        let mut g = state();
        let Some(s) = g.as_mut() else { return };
        let (a, b) = (system, system + len);
        let meeting = s.meeting(a, b);
        meeting
            .into_iter()
            .filter_map(|address| {
                let p = s.pieces.get_mut(&address)?;
                #[cfg(feature = "diagnostics")]
                if p.bound {
                    add(FILLED_BOUND, 1);
                    p.bound = false;
                }
                let from = a.max(p.system);
                let to = b.min(p.system + p.used);
                (to > from).then(|| (address, p.id, from, to - from, (from - p.system) as u64))
            })
            .collect()
    };
    if found.is_empty() {
        add(FILLS_NO_PIECE, 1);
    }
    for (address, id, from, n, at) in found {
        go_up(address, id, from, n, at);
        add(FILLS, 1);
        add(FILL_BYTES, n as u64);
    }
}

/// The streaming allocator takes the memory `[system, system + len)` back
/// (`crate::pager`'s `released` callback): the pieces whose system copies
/// meet it are released.
pub fn released(system: usize, len: usize) {
    if RANGE[1].load(Relaxed) == 0 {
        return;
    }
    let mut g = state();
    let Some(s) = g.as_mut() else { return };
    for address in s.meeting(system, system + len.max(1)) {
        s.release(address);
        add(RELEASED, 1);
    }
}

/// The buffer of pieces whose slots hold `address`: its slots' first address,
/// its bytes and the card buffer. None outside the range or in a slot with no
/// buffer.
pub(crate) fn buffer_at(address: u64) -> Option<(u64, u64, ID3D12Resource)> {
    if !holds(address, 1) {
        return None;
    }
    let g = state();
    let s = g.as_ref()?;
    let slot = ((address - s.base) / LARGE) as u32;
    let (&first, b) = s.buffers.range(..=slot).next_back().filter(|(f, b)| slot < **f + b.slots)?;
    Some((s.slot_address(first), b.size, b.resource.clone()?))
}

/// The host copy object of the buffer that holds `address`, a piece's
/// address (`crate::shadow` `found`, before anything else, where it asks
/// this module); None outside the range or in a slot with no buffer.
#[track_caller]
pub(crate) fn answer(address: u64) -> Option<Arc<Shadow>> {
    if !holds(address, 1) {
        return None;
    }
    let shadow = SHADOWS.read().unwrap_or_else(|e| e.into_inner()).get(slot_of(address) as usize)?.clone();
    #[cfg(feature = "diagnostics")]
    {
        ANSWERED.note(std::panic::Location::caller(), 1);
        if let Some(s) = state().as_mut()
            && let Some(address) = s.at(address).map(|(a, _)| *a)
            && let Some(p) = s.pieces.get_mut(&address)
        {
            p.bound = true;
        }
    }
    if shadow.is_none() {
        no_buffer_asked();
    }
    shadow
}

/// Diagnostics: an address of the arena reached the card with no piece
/// behind it (`crate::shadow` `found`): answered as any title memory, and
/// counted with its asker.
#[cfg(feature = "diagnostics")]
pub(crate) fn arena_asked(address: u64, at: &'static std::panic::Location<'static>) {
    ARENA_ASKERS.note(at, 1);
    let mut first = FIRST_ARENA.lock().unwrap_or_else(|e| e.into_inner());
    if first.len() < 8 && !first.contains(&(address >> 16)) {
        first.push(address >> 16);
    }
}

/// The first address of the live piece holding `address`; none outside the
/// range or where no piece lives (`crate::table_buffers`'s census).
pub(crate) fn piece_at(address: u64) -> Option<u64> {
    if !holds(address, 1) {
        return None;
    }
    let g = state();
    g.as_ref()?.at(address).map(|(&a, _)| a)
}

/// The live piece holding `address`: its first address and its bytes (on
/// 256); none outside the range or where no piece lives
/// (`crate::table_buffers::rows`).
pub(crate) fn piece_span(address: u64) -> Option<(u64, u64)> {
    if !holds(address, 1) {
        return None;
    }
    let g = state();
    g.as_ref()?.at(address).map(|(&a, p)| (a, p.len))
}

/// Live pieces, their bytes, and the bytes of the buffers of their own
/// (`crate::streamwin`'s line).
pub(crate) fn memory() -> (u64, u64, u64) {
    let g = state();
    g.as_ref().map_or((0, 0, 0), |s| {
        (
            s.pieces.len() as u64,
            s.pieces.values().map(|p| p.len).sum(),
            s.buffers.values().filter(|b| b.free.is_none()).map(|b| b.size).sum(),
        )
    })
}

/// The first address of the range of pieces' addresses, once it is open.
pub(crate) fn base() -> Option<u64> {
    (RANGE[1].load(Relaxed) != 0).then(|| RANGE[0].load(Relaxed))
}

/// The system copy of piece address `address`: where the CPU finds the
/// bytes the piece was made from. None for an address with no live piece.
pub fn system(address: u64) -> Option<u64> {
    if !holds(address, 1) {
        return None;
    }
    let g = state();
    let (a, p) = g.as_ref()?.at(address)?;
    Some(p.system as u64 + (address - a))
}

/// Who reads at an address it was given ([`readable`]).
#[derive(Clone, Copy)]
pub(crate) enum Reader {
    /// A fill of constants or of a list's scratch memory (`HostList::defer_fill`).
    Fill = 0,
    /// A table's constant view off 256 bytes inside a piece (`crate::draw`).
    Constants = 1,
    /// Rectangle expansion (`crate::draw`).
    Rects = 2,
    /// The ray-tracing input's vertex header (`crate::rt`, `crate::hwrt`).
    Header = 3,
    /// The packed indices of format 53 (`crate::bvh`, `crate::hwrt`).
    PackedIndices = 4,
    /// A `Map` of a resource object at a piece (`crate::resource`).
    Map = 5,
}

const READERS: [&str; 6] = ["fills", "constant views", "rectangles", "vertex headers", "packed indices", "maps"];

/// Where the layer reads `[at, at + len)` (an address it was given): a
/// piece's system copy for a piece's address (counted by reader, and apart
/// where a program was declared to write the piece: its bytes on the card
/// are not the system copy's), else `at`.
pub(crate) fn readable(at: u64, len: u64, reader: Reader) -> u64 {
    if !holds(at, len) {
        return at;
    }
    let g = state();
    let Some((a, p)) = g.as_ref().and_then(|s| s.at(at)) else {
        add(READ_NO_PIECE, 1);
        return at;
    };
    add(READS + reader as usize, 1);
    if p.written {
        add(READS_WRITTEN + reader as usize, 1);
    }
    p.system as u64 + (at - a)
}

/// [`readable`] for a piece no program was declared to write: None for
/// the address of one that was (its bytes on the card are not the system
/// copy's).
pub(crate) fn readable_unwritten(at: u64, len: u64, reader: Reader) -> Option<u64> {
    if !holds(at, len) {
        return Some(at);
    }
    let g = state();
    let Some((a, p)) = g.as_ref().and_then(|s| s.at(at)) else {
        add(READ_NO_PIECE, 1);
        return Some(at);
    };
    if p.written {
        return None;
    }
    add(READS + reader as usize, 1);
    Some(p.system as u64 + (at - a))
}

/// Shaders were declared to write `[address, address + len)`, piece
/// addresses: the piece is the GPU's from now on. Counted by asker, kind
/// and bind.
#[track_caller]
pub(crate) fn gpu_written(address: u64, len: u64) {
    if !holds(address, len) {
        return;
    }
    let mut g = state();
    let Some(s) = g.as_mut() else { return };
    let Some(a) = s.at(address).map(|(a, _)| *a) else {
        add(WRITES_NO_PIECE, 1);
        return;
    };
    let Some(p) = s.pieces.get_mut(&a) else { return };
    p.written = true;
    add(WRITES + p.kind as usize, 1);
    add(WRITE_BYTES, len);
    #[cfg(feature = "diagnostics")]
    {
        WRITERS.note(std::panic::Location::caller(), 1);
        let bind = p.bind;
        drop(g);
        let mut binds = WRITE_BINDS.lock().unwrap_or_else(|e| e.into_inner());
        *binds.entry(bind).or_default() += 1;
    }
}

/// A write the layer would make itself at a piece's address.
#[derive(Clone, Copy)]
pub(crate) enum Refused {
    /// The ray-tracing post-build size (`crate::rt`).
    PostBuild = 0,
    /// A list's write of a value (`crate::list` `defer_write_on`, `crate::queue`).
    ListWrite = 1,
    /// A title copy made in memory, to or from a piece (`crate::host`
    /// `copy_mapped`).
    TitleCopy = 2,
}

const REFUSALS: [&str; 3] = ["post-build sizes", "list writes", "title copies in memory"];

/// A write at a piece's address is refused: counted, the first of each
/// kind said.
pub(crate) fn refused(what: Refused, at: u64, len: u64) {
    add(REFUSED_WRITES + what as usize, 1);
    static SAID: [std::sync::Once; 3] = [const { std::sync::Once::new() }; 3];
    SAID[what as usize].call_once(|| {
        tracing::warn!(
            at = format_args!("{at:#x}"),
            len,
            "pieces: a write of the layer's own at a piece's address is refused ({}; said once per kind, counted)",
            REFUSALS[what as usize]
        )
    });
}

/// A write of ours into title memory the layer makes for the card's work.
#[derive(Clone, Copy)]
pub(crate) enum Ours {
    /// A list's bottom-of-pipe write (`crate::queue`).
    BottomOfPipe = 0,
    /// A title copy carried out in memory (`crate::host` `copy_mapped`).
    TitleCopy = 1,
}

/// A write of ours into `[at, at + len)` that meets a live piece's system
/// copy is counted (none expected: the piece does not see it).
pub(crate) fn ours(at: usize, len: usize, kind: Ours) {
    if RANGE[1].load(Relaxed) == 0 || !in_streamed(at, len.max(1)) {
        return;
    }
    let meets = state().as_ref().is_some_and(|s| !s.meeting(at, at + len.max(1)).is_empty());
    if meets {
        add(OURS + kind as usize, 1);
    }
}

/// The compute graph's source object `object` (`gbuf_uav_alias_slot_create_q`,
/// replaced by the front end) asks for `size` bytes over its buffer: its
/// piece's address, the memory the title's new buffer is
/// made at. None (counted) for a source with no piece; a size past the
/// piece's end is counted and the piece's address given.
pub fn alias_source(object: usize, size: u64) -> Option<u64> {
    if RANGE[1].load(Relaxed) == 0 {
        return None;
    }
    // (One with no piece is answered with no lock: [`WITH_PIECE`].)
    if !may_have_piece(object) {
        add(ALIAS_NO_PIECE, 1);
        return None;
    }
    let g = state();
    let s = g.as_ref()?;
    let Some(&address) = s.by_object.get(&object) else {
        add(ALIAS_NO_PIECE, 1);
        return None;
    };
    if s.at(address).is_some_and(|(a, p)| address - a + size > p.len) {
        add(ALIAS_PAST_END, 1);
    }
    Some(address)
}

/// The ray-tracing input reads the 32 bytes before the vertex buffer at
/// `vb` from `header` (`crate::rt`, `crate::hwrt`): counted when `vb` is a
/// piece's and the header lies outside that piece (the format's header is
/// shorter than the input reads).
pub(crate) fn header(header: u64, vb: u64) {
    if !holds(vb, 1) {
        return;
    }
    let g = state();
    let Some(s) = g.as_ref() else { return };
    let same = match (s.at(header), s.at(vb)) {
        (Some((a, _)), Some((b, _))) => a == b,
        _ => false,
    };
    if !same {
        add(HEADER_OUTSIDE, 1);
    }
}

// ---- counts ----

mod at {
    pub(super) const MADE: usize = 0; // by kind, 3
    pub(super) const MADE_BYTES: usize = 3;
    pub(super) const MADE_US: usize = 4;
    pub(super) const OVER_LIVE: usize = 5;
    pub(super) const REFUSED: usize = 6;
    pub(super) const NO_SLOT: usize = 7;
    pub(super) const NO_BUFFER: usize = 8;
    pub(super) const LARGE_MADE: usize = 9;
    pub(super) const OWN_MADE: usize = 10;
    pub(super) const RELEASED: usize = 11;
    pub(super) const SETTLED: usize = 12;
    pub(super) const FILLS: usize = 13;
    pub(super) const FILL_BYTES: usize = 14;
    pub(super) const FILLS_NO_PIECE: usize = 15;
    pub(super) const FILLED_BOUND: usize = 16;
    pub(super) const NO_UPLOAD: usize = 17;
    pub(super) const UNREADABLE: usize = 18;
    pub(super) const WAITS: usize = 19;
    pub(super) const WAIT_TIMEOUTS: usize = 20;
    pub(super) const READS: usize = 21; // by reader, 6
    pub(super) const READS_WRITTEN: usize = 27; // by reader, 6
    pub(super) const READ_NO_PIECE: usize = 33;
    pub(super) const WRITES: usize = 34; // by kind, 3
    pub(super) const WRITE_BYTES: usize = 37;
    pub(super) const WRITES_NO_PIECE: usize = 38;
    pub(super) const REFUSED_WRITES: usize = 39; // by kind, 3
    pub(super) const OURS: usize = 42; // by kind, 2
    pub(super) const ALIAS_NO_PIECE: usize = 44;
    pub(super) const ALIAS_PAST_END: usize = 45;
    pub(super) const HEADER_OUTSIDE: usize = 46;
    pub(super) const VERTEX_CONSTANT: usize = 47;
    pub(super) const UPLOADED: usize = 48;
    pub(super) const UPLOADED_BYTES: usize = 49;
    pub(super) const REMADE: usize = 50;
    pub(super) const OVER_BYTES: usize = 51;
    pub(super) const ENDED: usize = 52;
    pub(super) const ENDED_NO_PIECE: usize = 53;
    pub(super) const COPY_WAITS: usize = 54;
    pub(super) const RECTS_GONE: usize = 55;
    pub(super) const LOOKUP_NONE: usize = 56;
    pub(super) const UNLOCKED_MADE: usize = 57;
    pub(super) const RACE_KEPT: usize = 58;
    pub(super) const FAST_REJECTS: usize = 59;
    pub(super) const RUNS_INDEXED: usize = 60;
    pub(super) const RUNS_LOOKED: usize = 61;
    pub(super) const VIEWS_AGAIN: usize = 62;
    pub(super) const COUNTS: usize = 63;
}
use at::*;

static FRAME: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];

#[inline]
fn add(i: usize, n: u64) {
    FRAME[i].fetch_add(n, Relaxed);
}

/// The copy queue was told to wait for tile mappings of the pieces'
/// buffers before a submission's copies.
pub(crate) fn copies_waited() {
    add(COPY_WAITS, 1);
}

/// The rectangle expansion found a piece's system copy gone at submission:
/// its vertices were zeroed.
pub(crate) fn rects_gone() {
    add(RECTS_GONE, 1);
}

/// A lookup of a host copy (`crate::shadow`) asked for an address of the
/// range in a slot with no buffer: answered as a missing buffer. No lock.
pub(crate) fn no_buffer_asked() {
    add(LOOKUP_NONE, 1);
}

/// The frame lines once a second (before submissions, beside
/// `crate::poolheap::tick`), with the switch on.
pub(crate) fn tick() {
    if !on() {
        return;
    }
    static LAST: Mutex<Option<(u64, std::time::Instant)>> = Mutex::new(None);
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
    line(frames);
}

/// The copies a submission sent up (from [`take`]).
pub(crate) fn sent(copies: &[CopyUp]) {
    add(UPLOADED, copies.len() as u64);
    add(UPLOADED_BYTES, copies.iter().map(|c| c.len).sum());
}

/// Counts by where in our code they were asked: the place (a `&'static
/// Location` as an address, 0 while free) and its count. No lock.
#[cfg(feature = "diagnostics")]
struct Askers([(AtomicUsize, AtomicU64); 32]);

#[cfg(feature = "diagnostics")]
impl Askers {
    const fn new() -> Askers {
        Askers([const { (AtomicUsize::new(0), AtomicU64::new(0)) }; 32])
    }

    fn note(&self, at: &'static std::panic::Location<'static>, n: u64) {
        let key = std::ptr::from_ref(at) as usize;
        for slot in &self.0 {
            let held = slot.0.load(Relaxed);
            let ours = held == key
                || (held == 0 && slot.0.compare_exchange(0, key, Relaxed, Relaxed).map_or_else(|now| now == key, |_| true));
            if ours {
                slot.1.fetch_add(n, Relaxed);
                return;
            }
        }
    }

    /// The counts since the last take, largest first, as "where n".
    fn take(&self, frames: f64) -> (f64, String) {
        let mut v: Vec<(String, u64)> = self
            .0
            .iter()
            .filter_map(|slot| {
                let (key, n) = (slot.0.load(Relaxed), slot.1.swap(0, Relaxed));
                // SAFETY: a key is the address of the `&'static Location` it was stored from.
                (key != 0 && n > 0).then(|| (unsafe { &*(key as *const std::panic::Location<'static>) }.to_string(), n))
            })
            .collect();
        v.sort_by(|x, y| y.1.cmp(&x.1));
        let all = v.iter().map(|a| a.1).sum::<u64>() as f64 / frames;
        let named = v.iter().take(8).map(|(at, n)| format!("{at} {:.1}", *n as f64 / frames)).collect::<Vec<_>>().join(", ");
        (all, named)
    }
}

#[cfg(feature = "diagnostics")]
static ANSWERED: Askers = Askers::new();
#[cfg(feature = "diagnostics")]
static ARENA_ASKERS: Askers = Askers::new();
#[cfg(feature = "diagnostics")]
static WRITERS: Askers = Askers::new();
/// The first 64 KiB blocks of the arena asked for with no piece since the
/// last line.
#[cfg(feature = "diagnostics")]
static FIRST_ARENA: Mutex<Vec<u64>> = Mutex::new(Vec::new());
/// Shader writes declared by the piece's bind, since the last line.
#[cfg(feature = "diagnostics")]
static WRITE_BINDS: Mutex<BTreeMap<u16, u64>> = Mutex::new(BTreeMap::new());
/// Pieces made by bind bit, since the last line.
#[cfg(feature = "diagnostics")]
static BIND_BITS: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
/// The classes of the pieces of kind "other" seen, each named once.
#[cfg(feature = "diagnostics")]
static OTHER_CLASSES: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// Diagnostics, since the start: buffer objects made over bytes of a live
/// piece, by whether the bytes are the first object's exactly or only meet
/// them, and by whether the first object's header is still as it was made.
#[cfg(feature = "diagnostics")]
static OVER: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
/// The first of them, named.
#[cfg(feature = "diagnostics")]
static OVER_NAMED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Diagnostics: buffer object `object` is made over bytes of the live
/// piece `old` at `address`: counted by what the two are, the first 24
/// named with the title's chain at the second making. A live piece's
/// object was not ended by the title (`ended`); whether it is still there
/// is read from its header: its memory (+0x18) the piece's system copy
/// and, unless it is a constant buffer (whose +0x38 is a view record), its
/// +0x38 the piece's address. A header that changed is a placed object
/// whose chunk was used again with no end.
#[cfg(feature = "diagnostics")]
#[allow(clippy::too_many_arguments)]
fn made_over(address: u64, old: &Piece, made: u64, object: usize, vtable: usize, system: usize, len: usize, bind: u16) {
    let word = |at: usize| {
        let mut held = [0u8; 8];
        crate::host::read_into((old.object + at) as *const u8, &mut held).then(|| u64::from_le_bytes(held))
    };
    let as_made = word(0x18) == Some(old.system as u64) && (old.bind & 4 != 0 || word(0x38) == Some(address));
    let same_bytes = old.system == system && old.used == len;
    let case = usize::from(!same_bytes) * 2 + usize::from(!as_made);
    OVER[case].fetch_add(1, Relaxed);
    static NAMED: AtomicU64 = AtomicU64::new(0);
    if NAMED.fetch_add(1, Relaxed) < 24 {
        OVER_NAMED.lock().unwrap_or_else(|e| e.into_inner()).push(format!(
            "first: object {:#x} {:?} bind {:#x} memory {:#x}+{:#x} made {} makings ago, its header {}; second: \
             object {object:#x} {:?} bind {bind:#x} memory {system:#x}+{len:#x}; by {}",
            old.object,
            old.kind,
            old.bind,
            old.system,
            old.used,
            made.saturating_sub(old.id),
            if as_made { "as it was made" } else { "changed" },
            kind_of(vtable),
            crate::writers::chain_text(&crate::writers::title_chain()),
        ));
    }
}

/// Diagnostics: a piece made with bind `bind`: counted by bit; one with a
/// vertex or index bit and the constant-buffer bit (its +0x38 a record,
/// which the rewritten loads would bind as an address) is named once; a
/// class of kind "other" is named once.
#[cfg(feature = "diagnostics")]
fn made_bind(bind: u16, kind: Kind, vtable: usize) {
    for (bit, n) in BIND_BITS.iter().enumerate() {
        if bind >> bit & 1 != 0 {
            n.fetch_add(1, Relaxed);
        }
    }
    if bind & 3 != 0 && bind & 4 != 0 {
        add(VERTEX_CONSTANT, 1);
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::warn!(
                bind = format_args!("{bind:#x}"),
                vtable = format_args!("{vtable:#x}"),
                "pieces: a buffer with a vertex or index bind and the constant-buffer bit has a piece; its +0x38 is a \
                 view record, which the root view loads take for an address (said once; counted)"
            )
        });
    }
    if kind == Kind::Other {
        let mut seen = OTHER_CLASSES.lock().unwrap_or_else(|e| e.into_inner());
        if !seen.contains(&vtable) {
            seen.push(vtable);
            tracing::debug!(
                vtable = format_args!("{vtable:#x}"),
                bind = format_args!("{bind:#x}"),
                "pieces: a piece of a buffer object of another class than placed buffers and vertex buffers (said once \
                 per class)"
            );
        }
    }
}

/// The frame lines (the counts since the last line, per frame), with the
/// range open.
pub fn line(frames: f64) {
    if RANGE[1].load(Relaxed) == 0 {
        return;
    }
    let c: [u64; COUNTS] = std::array::from_fn(|i| FRAME[i].swap(0, Relaxed));
    let per = |i: usize| c[i] as f64 / frames;
    let mb = |i: usize| c[i] as f64 / 1e6 / frames;
    let (live, live_bytes, large, own, resting, waiting) = state().as_ref().map_or((0, 0, 0, 0, 0, 0), |s| {
        (
            s.pieces.len(),
            s.pieces.values().map(|p| p.len).sum::<u64>(),
            s.buffers.values().filter(|b| b.free.is_some()).count(),
            s.buffers.values().filter(|b| b.free.is_none()).count(),
            s.resting.len(),
            s.bytes,
        )
    });
    tracing::info!(
        "  pieces per frame: made {:.2} placed, {:.2} vertex copies, {:.2} other ({:.2} MB, {:.2} ms on the making \
         threads); vertex copies' fills {:.2} ({:.3} MB), fills with no piece {:.2}; copies sent up {:.2} ({:.2} MB); \
         released by the allocator {:.2}, at their object's end {:.2} (ends of objects in the arena with no piece \
         {:.2}), at their object's making again {:.2}; spaces free again once the submissions started at their \
         release finished {:.2}; buffer objects made over bytes a live piece has {:.2} ({:.3} MB of such bytes); large \
         buffers made {:.3}, own buffers made {:.3} (made with no lock held {}, of them large ones that lost the \
         race and were kept as room {}); objects with no piece answered with no lock {:.2}; free runs found \
         through their size classes {:.2} (runs looked at in the least class {:.2}); now \
         {live} pieces ({} MB), {large} large buffers, {own} own buffers, {resting} spaces waiting, {:.1} MB up \
         waiting; refused (served from title memory) {}: no slot {}, no buffer {}; upload memory refused {}, reads \
         not all there {}, waits for upload memory {:.2} ({:.2} gave up after 1 s)",
        per(MADE),
        per(MADE + 1),
        per(MADE + 2),
        mb(MADE_BYTES),
        c[MADE_US] as f64 / 1e3 / frames,
        per(FILLS),
        mb(FILL_BYTES),
        per(FILLS_NO_PIECE),
        per(UPLOADED),
        mb(UPLOADED_BYTES),
        per(RELEASED),
        per(ENDED),
        per(ENDED_NO_PIECE),
        per(REMADE),
        per(SETTLED),
        per(OVER_LIVE),
        mb(OVER_BYTES),
        per(LARGE_MADE),
        per(OWN_MADE),
        c[UNLOCKED_MADE],
        c[RACE_KEPT],
        per(FAST_REJECTS),
        per(RUNS_INDEXED),
        per(RUNS_LOOKED),
        live_bytes >> 20,
        waiting as f64 / 1e6,
        c[REFUSED],
        c[NO_SLOT],
        c[NO_BUFFER],
        c[NO_UPLOAD],
        c[UNREADABLE],
        per(WAITS),
        per(WAIT_TIMEOUTS),
    );
    let n = crate::sparse::counts(crate::sparse::Class::Geometry);
    let mib = |b: u64| b as f64 / (1 << 20) as f64;
    // What the live pieces would hold with memory in steps of each size:
    // the steps any piece lies on (the pieces are in address order).
    const STEPS: [u64; 4] = [64 << 10, 256 << 10, 1 << 20, 4 << 20];
    let on_steps: [u64; 4] = state().as_ref().map_or([0; 4], |s| {
        let mut held = [0u64; 4];
        let mut next = [0u64; 4];
        for (&address, p) in &s.pieces {
            for (i, step) in STEPS.iter().enumerate() {
                let first = (address / step).max(next[i]);
                let end = (address + p.len).div_ceil(*step);
                if end > first {
                    held[i] += (end - first) * step;
                    next[i] = end;
                }
            }
        }
        held
    });
    tracing::info!(
        "  pieces, the large buffers as reserved buffers with memory where pieces lie (tiled resources tier {}; from \
         tier 2): {} alive ({:.0} MB reserved, {:.1} MB with memory in {} chunks mapped, {} heaps); per frame: chunks \
         mapped {:.2}, unmapped {:.2}, the copy queue told to wait for mappings {:.2}; chunks given memory with no \
         lock held {}, of them given memory first by another thread (the piece went back) {}; since the start: pieces refused \
         for want of a chunk's memory {} (expected 0), large buffers made whole instead {}; the live pieces lie on \
         {:.0} MB in steps of 64 KiB, {:.0} of 256 KiB, {:.0} of 1 MiB, {:.0} of 4 MiB (own buffers with them)",
        n.tier,
        n.buffers,
        mib(n.reserved),
        mib(n.held),
        n.mapped,
        n.heaps,
        n.maps as f64 / frames,
        n.unmaps as f64 / frames,
        per(COPY_WAITS),
        n.unlocked,
        n.lost,
        n.refused,
        n.whole,
        mib(on_steps[0]),
        mib(on_steps[1]),
        mib(on_steps[2]),
        mib(on_steps[3]),
    );
    tracing::info!(
        "  pieces per frame, shader writes declared into pieces {:.2} MB, by kind {}; into the range with no piece {:.2}",
        mb(WRITE_BYTES),
        KINDS.iter().enumerate().map(|(i, k)| format!("{k} {:.2}", per(WRITES + i))).collect::<Vec<_>>().join(", "),
        per(WRITES_NO_PIECE),
    );
    #[cfg(feature = "diagnostics")]
    {
        let (writes, writers) = WRITERS.take(frames);
        let binds: BTreeMap<u16, u64> = std::mem::take(&mut *WRITE_BINDS.lock().unwrap_or_else(|e| e.into_inner()));
        tracing::debug!(
            "  pieces per frame, shader writes declared into pieces by asker {writes:.2} ({writers}), by bind {}",
            binds.iter().map(|(b, n)| format!("{b:#x} {:.2}", *n as f64 / frames)).collect::<Vec<_>>().join(", "),
        );
        let (answered, answerers) = ANSWERED.take(frames);
        let (arena, arena_askers) = ARENA_ASKERS.take(frames);
        let first: Vec<u64> = std::mem::take(&mut *FIRST_ARENA.lock().unwrap_or_else(|e| e.into_inner()));
        tracing::debug!(
            "  pieces per frame, lookups answered from pieces' own host copies {answered:.0} ({answerers}; a bind kept \
             by a draw's memo or a staged view asks once); arena addresses with no piece answered as title memory \
             {arena:.1} ({arena_askers}; the first blocks: {})",
            first.iter().map(|b| format!("{:#x}", b << 16)).collect::<Vec<_>>().join(", "),
        );
    }
    tracing::debug!(
        "  pieces per frame, the layer's reads at a piece's address, from its system copy: {}; of pieces a program was \
         declared to write (the card's bytes differ): {}; at an address of the range with no piece {:.2}; host copies \
         asked for in a slot with no buffer (answered as none) {:.2}; rectangles \
         whose system copy was gone at submission (not drawn) {:.2}; writes of ours refused (expected 0): {}; \
         writes of ours into a live piece's system copy (expected 0): bottom-of-pipe {:.2}, title copies {:.2}; host \
         slots made again as a buffer of pieces changed under them {:.2}",
        READERS.iter().enumerate().map(|(i, r)| format!("{r} {:.2}", per(READS + i))).collect::<Vec<_>>().join(", "),
        READERS.iter().enumerate().map(|(i, r)| format!("{r} {:.2}", per(READS_WRITTEN + i))).collect::<Vec<_>>().join(", "),
        per(READ_NO_PIECE),
        per(LOOKUP_NONE),
        per(RECTS_GONE),
        REFUSALS.iter().enumerate().map(|(i, r)| format!("{r} {:.2}", per(REFUSED_WRITES + i))).collect::<Vec<_>>().join(", "),
        per(OURS),
        per(OURS + 1),
        per(VIEWS_AGAIN),
    );
    tracing::debug!(
        "  pieces per frame, the title's premises: with a vertex or index bit and the constant-buffer bit {:.2} \
         (expected 0); vertex copies filled again after a lookup answered from them {:.2} (expected 0); ray-tracing \
         vertex headers outside the vertex buffer's piece {:.2}; compute graph sources with no piece {:.2}, asking past \
         their piece's end {:.2}",
        per(VERTEX_CONSTANT),
        per(FILLED_BOUND),
        per(HEADER_OUTSIDE),
        per(ALIAS_NO_PIECE),
        per(ALIAS_PAST_END),
    );
    #[cfg(feature = "diagnostics")]
    {
        let bits: Vec<String> = BIND_BITS
            .iter()
            .enumerate()
            .filter_map(|(bit, n)| {
                let n = n.swap(0, Relaxed);
                (n > 0).then(|| format!("{:#x} {:.2}", 1u32 << bit, n as f64 / frames))
            })
            .collect();
        tracing::debug!("  pieces per frame, made by bind bit {}", if bits.is_empty() { "none".to_owned() } else { bits.join(", ") });
        let over: Vec<u64> = OVER.iter().map(|n| n.load(Relaxed)).collect();
        if over.iter().any(|&n| n > 0) {
            tracing::debug!(
                "  pieces, buffer objects made over bytes of a live piece since the start: over the same bytes, the first \
                 object's header as it was made {}, changed {}; over other bytes that meet them, as it was made {}, \
                 changed {}",
                over[0],
                over[1],
                over[2],
                over[3],
            );
            for line in std::mem::take(&mut *OVER_NAMED.lock().unwrap_or_else(|e| e.into_inner())).iter() {
                tracing::debug!("  pieces, a buffer object made over bytes of a live piece: {line}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: u64 = 0x80_0000_0000;

    /// A table of `slots` slots at [`BASE`] that makes no card buffers.
    fn table(slots: u32) -> State {
        let mut s = State::new(BASE, slots);
        s.no_card = true;
        s
    }

    /// A piece of `len` bytes for object `object` over system memory at `system`.
    fn piece(s: &mut State, object: usize, system: usize, len: usize) -> Option<u64> {
        let plen = (len as u64).max(1).next_multiple_of(UNIT);
        s.insert(object, Kind::Other, system, len, plen, 0).map(|(a, _)| a)
    }

    #[test]
    fn units_are_taken_first_fit_and_joined_when_given_back() {
        let mut free = BTreeMap::from([(0, UNITS)]);
        assert_eq!(take_units(&mut free, 4), Some(0));
        assert_eq!(take_units(&mut free, 2), Some(4));
        assert_eq!(take_units(&mut free, 1), Some(6));
        give(&mut free, 4, 2);
        assert_eq!(take_units(&mut free, 3), Some(7), "a hole too small is passed over");
        assert_eq!(take_units(&mut free, 2), Some(4), "the hole is taken by what fits");
        give(&mut free, 0, 4);
        give(&mut free, 4, 2);
        give(&mut free, 6, 1);
        give(&mut free, 7, 3);
        assert_eq!(free, BTreeMap::from([(0, UNITS)]), "all joined again");
        assert_eq!(take_units(&mut free, UNITS + 1), None);
    }

    /// The runs by size class find, at every step of a few thousand random takes and gives, the
    /// run a first-fit walk finds, and their two indexes agree.
    #[test]
    fn free_runs_find_what_first_fit_finds() {
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move |below: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % u64::from(below)) as u32
        };
        for units in [20_000, UNITS] {
            let mut runs = FreeRuns::full(units);
            let mut plain = BTreeMap::from([(0, units)]);
            let mut live: Vec<(u32, u32)> = Vec::new();
            let (mut found, mut refused) = (0, 0);
            for step in 0..6000 {
                if live.is_empty() || next(5) < 3 {
                    // Mostly small, now and then large (a class of its own, or past every run).
                    let n = match next(10) {
                        0 => 1 + next(units / 4),
                        1..=3 => 1 + next(2048),
                        _ => 1 + next(64),
                    };
                    let got = runs.take(n);
                    assert_eq!(got, take_units(&mut plain, n), "step {step}: {n} units");
                    match got {
                        Some(first) => {
                            live.push((first, n));
                            found += 1;
                        }
                        None => refused += 1,
                    }
                } else {
                    let (first, n) = live.swap_remove(next(live.len() as u32) as usize);
                    runs.give(first, n);
                    give(&mut plain, first, n);
                }
                assert_eq!(runs.at, plain, "step {step}");
                if step % 97 == 0 {
                    for (c, firsts) in runs.by_class.iter().enumerate() {
                        assert_eq!(runs.held & (1 << c) != 0, !firsts.is_empty(), "step {step}: class {c} marked");
                        for f in firsts {
                            assert_eq!(runs.at.get(f).map(|&n| FreeRuns::class(n)), Some(c), "step {step}");
                        }
                    }
                    assert_eq!(runs.by_class.iter().map(BTreeSet::len).sum::<usize>(), runs.at.len());
                }
            }
            assert!(found > 1000 && refused > 0, "{units} units: {found} found, {refused} refused");
        }
    }

    #[test]
    fn pieces_are_packed_on_256_bytes_in_the_first_slot() {
        let mut s = table(4);
        let a = piece(&mut s, 1, 0x1000, 100).unwrap();
        let b = piece(&mut s, 2, 0x2000, 256).unwrap();
        let c = piece(&mut s, 3, 0x3000, 257).unwrap();
        let d = piece(&mut s, 4, 0x4000, 0).unwrap();
        assert_eq!((a, b, c, d), (BASE, BASE + 256, BASE + 512, BASE + 1024));
        assert_eq!(s.large_made, 1, "one large buffer holds them all");
        assert_eq!(s.at(BASE + 300).map(|(a, _)| *a), Some(b));
        assert_eq!(s.at(BASE + 1024 + 255).map(|(a, _)| *a), Some(d), "an empty piece takes one unit");
        assert!(s.at(BASE + 1024 + 256).is_none());
    }

    #[test]
    fn a_full_large_buffer_opens_the_next_slot_and_big_pieces_get_their_own() {
        let mut s = table(8);
        let most = (LARGE - TAIL) as usize;
        // Two pieces under half fill the first large buffer but for a little.
        let a = piece(&mut s, 1, 0x10000, (OWN - UNIT) as usize).unwrap();
        let b = piece(&mut s, 2, 0x20000, most - (OWN - UNIT) as usize).unwrap();
        assert_eq!((a, b), (BASE, BASE + OWN - UNIT));
        let c = piece(&mut s, 3, 0x30000, 1).unwrap();
        assert_eq!(c, BASE + LARGE, "the next large buffer, in the next slot");
        // Over half: a buffer of its own, of its size and the tail, in slots of its own.
        let own_len = (LARGE + LARGE / 2) as usize;
        let d = piece(&mut s, 4, 0x40000, own_len).unwrap();
        assert_eq!(d, BASE + 2 * LARGE);
        let own = s.buffers.get(&2).unwrap();
        assert!(own.free.is_none());
        assert_eq!(own.size, (own_len as u64 + TAIL).next_multiple_of(1 << 16));
        assert_eq!(own.slots, 2);
        assert_eq!(s.free_slots(1), Some(4));
        assert_eq!((s.large_made, s.own_made), (2, 1));
    }

    #[test]
    fn a_full_range_refuses() {
        let mut s = table(1);
        assert!(piece(&mut s, 1, 0x1000, LARGE as usize).is_none(), "an own buffer of two slots does not fit one");
        assert_eq!(piece(&mut s, 2, 0x1000, OWN as usize), Some(BASE));
        assert!(piece(&mut s, 3, 0x2000, OWN as usize + 1).is_none(), "the one slot is taken");
        assert!(piece(&mut s, 4, 0x3000, OWN as usize).is_none(), "the large buffer lacks room and no slot is left");
        assert_eq!(piece(&mut s, 5, 0x4000, 256), Some(BASE + OWN), "what fits still goes in");
    }

    #[test]
    fn released_space_rests_until_the_submissions_started_before_have_finished() {
        let mut s = table(4);
        let a = piece(&mut s, 1, 0x1000, 512).unwrap();
        let b = piece(&mut s, 2, 0x2000, 256).unwrap();
        assert_eq!(b, a + 512);
        // Released while submission 10 had begun.
        s.release_at(a, 10);
        assert!(s.at(a).is_none() && !s.by_object.contains_key(&1));
        assert!(s.meeting(0x1000, 0x1001).is_empty());
        // Up to 9 finished: the space still rests, a new piece goes past it.
        s.settle_upto(9);
        assert_eq!(piece(&mut s, 3, 0x3000, 256).unwrap(), b + 256);
        // 10 finished: the space is free again, and taken first fit.
        s.settle_upto(10);
        assert!(s.resting.is_empty());
        assert_eq!(piece(&mut s, 4, 0x4000, 512).unwrap(), a);
    }

    #[test]
    fn an_own_buffer_gives_its_slots_back_once_settled() {
        let mut s = table(4);
        let a = piece(&mut s, 1, 0x1000, (OWN + 1) as usize).unwrap();
        assert_eq!(a, BASE);
        assert_eq!(s.free_slots(1), Some(1));
        s.release_at(a, 3);
        assert_eq!(s.free_slots(1), Some(1), "its slot rests");
        s.settle_upto(3);
        assert_eq!(s.free_slots(1), Some(0));
        assert!(s.buffers.is_empty());
    }

    #[test]
    fn pieces_are_found_by_system_range_and_object() {
        let mut s = table(2);
        let a = piece(&mut s, 1, REACH - 16, 64).unwrap();
        let b = piece(&mut s, 2, REACH + 8, 8).unwrap();
        assert_eq!(s.meeting(REACH, REACH + 1), vec![a]);
        assert_eq!(s.meeting(REACH + 8, REACH + 9), vec![a, b], "system ranges may meet");
        assert!(s.meeting(REACH + 48, REACH + 64).is_empty());
        assert_eq!(s.by_object.get(&2), Some(&b));
        s.release_at(a, 0);
        assert_eq!(s.meeting(REACH, REACH + 16), vec![b]);
    }

    #[test]
    fn the_upload_bound_lets_one_making_through() {
        assert!(!over_bound(0, MOST * 2), "nothing waiting: a making of any size goes");
        assert!(!over_bound(MOST - 16, 16));
        assert!(over_bound(MOST - 16, 17));
        assert!(over_bound(1, MOST));
    }

    #[test]
    fn holds_is_the_range_test() {
        // No range open: nothing is a piece's (switch off, or before `open`).
        if RANGE[1].load(Relaxed) == 0 {
            assert!(!holds(0, 1) && !holds(BASE, 1));
        }
        let (base, size) = (BASE, 2 * LARGE);
        assert!(in_range(base, base, size) && in_range(base + size - 1, base, size));
        assert!(!in_range(base - 1, base, size) && !in_range(base + size, base, size));
        assert!(!in_range(0, base, size), "below the range wraps past its size");
        assert!(!in_range(base, base, 0), "an empty range holds nothing");
    }

    /// With a host device: a large buffer made for a piece is found by an address inside it
    /// through the host copies (`crate::shadow::find`, `peek`), which copy nothing; a slot with
    /// no buffer is answered as none; and the piece's bytes, taken and sent ahead of the next
    /// submission, are in the buffer when that submission's list reads it.
    /// The tests that use the table behind `STATE` run one at a time.
    static GLOBAL: Mutex<()> = Mutex::new(());

    /// `take` on another thread, its result if it returned within `wait`.
    fn take_within(wait: std::time::Duration) -> (std::sync::mpsc::Receiver<usize>, Option<usize>) {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(take().len());
        });
        let got = rx.recv_timeout(wait).ok();
        (rx, got)
    }

    #[test]
    fn take_skips_the_lock_with_nothing_pending_and_takes_what_waits() {
        use std::time::Duration;
        let _one = GLOBAL.lock().unwrap_or_else(|e| e.into_inner());
        let mut held = state();
        let saved = held.replace(State::new(0xE0_0000_0000, 1));
        // Nothing pending (stored under the lock, as every writer does): `take`
        // returns while another thread holds the lock.
        TAKEABLE.store(false, Ordering::Release);
        NEXT_REST.store(u64::MAX, Ordering::Release);
        assert_eq!(take_within(Duration::from_secs(10)).1, Some(0), "returned without the lock");
        drop(held);

        // Upload bytes counted (the path every making takes): the next `take`
        // waits for the lock and clears them.
        wait_for_room(64);
        assert!(TAKEABLE.load(Ordering::Acquire));
        let held = state();
        let (rx, early) = take_within(Duration::from_millis(200));
        assert_eq!(early, None, "something pending: take waits for the lock");
        drop(held);
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok(0));
        assert!(!TAKEABLE.load(Ordering::Acquire));
        assert_eq!(state().as_ref().map(|s| s.bytes), Some(0));

        // A copy queued is returned by the next `take` (with a host device to make buffers).
        if let Some(host) = crate::host::host()
            && let Some((buffer, _)) = host.upload_buffer_own(1 << 16)
        {
            {
                let mut g = state();
                let s = g.as_mut().expect("the test's table");
                s.copies.push(CopyUp { from: buffer.clone(), offset: 0, to: buffer, at: 256, len: 256 });
                TAKEABLE.store(true, Ordering::Release);
            }
            let copies = take();
            assert_eq!(copies.len(), 1, "the copy queued");
            assert_eq!((copies[0].at, copies[0].len), (256, 256));
            assert!(take().is_empty(), "taken once");
        }
        *state() = saved;
        TAKEABLE.store(false, Ordering::Release);
        NEXT_REST.store(u64::MAX, Ordering::Release);
    }

    /// `ended` on another thread for `object`, whether it returned within `wait`.
    fn ended_within(object: usize, wait: std::time::Duration) -> (std::sync::mpsc::Receiver<()>, bool) {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            ended(object, 0);
            let _ = tx.send(());
        });
        let got = rx.recv_timeout(wait).is_ok();
        (rx, got)
    }

    #[test]
    fn objects_with_no_piece_are_answered_without_the_lock() {
        use std::time::Duration;
        let _one = GLOBAL.lock().unwrap_or_else(|e| e.into_inner());
        // (Apart from `BASE` and the host test's range.)
        const AT: u64 = 0xD0_0000_0000;
        let (with, without) = (0x1234_5670usize, 0x7654_3210usize);
        assert_ne!(object_bucket(with), object_bucket(without), "two objects of different buckets");
        let mut held = state();
        let mut s = State::new(AT, 2);
        s.no_card = true;
        s.marks = true;
        for b in &WITH_PIECE {
            b.store(0, Ordering::Release);
        }
        let saved = held.replace(s);
        RANGE[0].store(AT, Relaxed);
        RANGE[1].store(2 * LARGE, Relaxed);
        let s = held.as_mut().expect("the test's table");
        assert!(!may_have_piece(with) && !may_have_piece(without));
        let (address, _) = s.insert(with, Kind::Other, 0x1000, 512, 512, 0).expect("a piece");
        assert!(may_have_piece(with), "right after its piece is made");
        assert!(!may_have_piece(without));

        // With the lock held here: the object with no piece is answered at once, the one with
        // a piece waits for the lock.
        assert!(ended_within(without, Duration::from_secs(10)).1, "no piece: no lock");
        assert_eq!(alias_source(without, 16), None);
        let (rx, early) = ended_within(with, Duration::from_millis(200));
        assert!(!early, "a piece: ended waits for the lock");
        drop(held);
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok(()));
        {
            let g = state();
            let s = g.as_ref().expect("the test's table");
            assert!(s.at(address).is_none() && !s.by_object.contains_key(&with), "released by its end");
        }
        assert!(!may_have_piece(with), "right after its piece is released");

        // Made again and released by the allocator: the same.
        let address = state().as_mut().expect("the test's table").insert(with, Kind::Other, 0x2000, 256, 256, 0).expect("a piece").0;
        assert!(may_have_piece(with));
        assert_eq!(alias_source(with, 16), Some(address));
        state().as_mut().expect("the test's table").release_at(address, 0);
        assert!(!may_have_piece(with));
        assert_eq!(alias_source(with, 16), None);

        RANGE[1].store(0, Relaxed);
        RANGE[0].store(0, Relaxed);
        *state() = saved;
        NEXT_REST.store(u64::MAX, Ordering::Release);
        for b in &WITH_PIECE {
            b.store(0, Ordering::Release);
        }
    }

    #[test]
    fn a_piece_is_found_by_the_host_copies_and_its_bytes_land() {
        use windows::Win32::Graphics::Direct3D12::D3D12_RANGE;
        let _one = GLOBAL.lock().unwrap_or_else(|e| e.into_inner());
        let Some(host) = crate::host::host() else {
            eprintln!("no host device; skipped");
            return;
        };
        // (Apart from `BASE`: `holds_is_the_range_test` may run beside this.)
        const AT: u64 = 0xC0_0000_0000;
        TEST_ON.store(true, Relaxed);
        open(AT as usize, (4 * LARGE) as usize);
        let bytes: Vec<u8> = (0..3000u32).map(|i| (i * 7 + 3) as u8).collect();
        let plen = (bytes.len() as u64).next_multiple_of(UNIT);
        let made = state().as_mut().expect("the range is open").insert(1, Kind::Other, bytes.as_ptr() as usize, bytes.len(), plen, 0);
        let (address, id) = made.expect("a piece");
        assert_eq!(address, AT, "the first piece of the first large buffer");
        go_up(address, id, bytes.as_ptr() as usize, bytes.len(), 0);

        let copy = crate::shadow::find(address + 16, 64).expect("the buffer's host copy");
        assert!(copy.pieces_buffer() && copy.owned() && copy.copies_nothing_for_test(), "the card's own, never refreshed");
        let peeked = crate::shadow::peek(address + LARGE - 1, 1).expect("the same copy to its last byte");
        assert!(Arc::ptr_eq(&copy, &peeked));
        assert!(crate::shadow::find(AT + 2 * LARGE, 16).is_none(), "a slot with no buffer");
        assert!(crate::shadow::peek(AT + 2 * LARGE, 16).is_none(), "and nothing was made for it");

        let (start, _, buffer) = buffer_at(address).expect("the buffer of the slot");
        let back = host.read_back_buffer(plen).expect("read-back memory");
        let list = host.new_list().expect("a list");
        // SAFETY: an open list; live buffers; the ranges lie in them.
        unsafe {
            list.list.CopyBufferRegion(&back, 0, &buffer, address - start, plen);
            list.list.Close().expect("close");
        }
        // The submission sends the mappings and the copies up ahead of the list.
        host.execute_sync_internal(&list);
        // SAFETY: a plain query.
        unsafe { host.device.GetDeviceRemovedReason() }.expect("the device is there");
        let mut landed = vec![0u8; bytes.len()];
        // SAFETY: a read-back buffer of `plen` bytes whose list has run.
        unsafe {
            let mut mapped = std::ptr::null_mut();
            back.Map(0, Some(&D3D12_RANGE { Begin: 0, End: bytes.len() }), Some(&mut mapped)).expect("map");
            landed.copy_from_slice(std::slice::from_raw_parts(mapped.cast::<u8>(), bytes.len()));
            back.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
        }
        list.reset();
        assert!(take().is_empty(), "the submission took the copy");
        assert_eq!(landed, bytes, "the piece's bytes are on the card");

        // (The range closed again for the other tests.)
        RANGE[1].store(0, Relaxed);
        *state() = None;
        TEST_ON.store(false, Relaxed);
    }

    #[test]
    fn slots_have_their_addresses() {
        let s = table(3);
        assert_eq!(s.slot_address(0), BASE);
        assert_eq!(s.slot_address(2), BASE + 2 * LARGE);
    }

    /// A piece put in a table by hand, with no buffer under it.
    fn raw_piece(slot: u32, offset: u64, len: u64, system: usize) -> Piece {
        Piece {
            id: 1,
            slot,
            offset,
            len,
            system,
            used: len as usize,
            object: system,
            bind: 0,
            kind: Kind::Other,
            written: false,
            span: None,
            #[cfg(feature = "diagnostics")]
            bound: false,
        }
    }

    fn with_piece(address: u64, p: Piece) -> State {
        let mut s = table(4);
        for part in p.system / REACH..=(p.system + p.used.max(1) - 1) / REACH {
            s.by_system.entry(part).or_default().push(address);
        }
        s.by_object.insert(p.object, address);
        s.pieces.insert(address, p);
        s
    }

    #[test]
    fn a_released_space_rests_until_the_submission_it_waits_for_has_finished() {
        let address = BASE + 2 * UNIT;
        let mut s = with_piece(address, raw_piece(0, 2 * UNIT, 4 * UNIT, 0x10_0000));
        // Submission 7 is the newest the title made (begun by the host, or
        // still in our thread's line).
        s.release_at(address, 7);
        assert!(s.pieces.is_empty() && s.by_object.is_empty() && s.by_system.is_empty());
        assert!(s.settle_upto(6).is_empty());
        assert_eq!(s.resting.len(), 1, "a list of submission 7 may still read it");
        assert!(s.told().freed.is_empty());
        s.settle_upto(7);
        assert!(s.resting.is_empty());
        let told = s.told();
        assert_eq!(told.freed, vec![(address, 4 * UNIT)]);
        assert!(told.moved.is_empty());
        assert!(s.told().freed.is_empty(), "told once");
    }

    #[test]
    fn spaces_rest_in_the_order_they_were_released() {
        let (a, b) = (BASE, BASE + 8 * UNIT);
        let mut s = with_piece(a, raw_piece(0, 0, UNIT, 0x20_0000));
        s.pieces.insert(b, raw_piece(0, 8 * UNIT, 2 * UNIT, 0x30_0000));
        s.release_at(a, 3);
        s.release_at(b, 5);
        s.settle_upto(4);
        assert_eq!(s.told().freed, vec![(a, UNIT)]);
        s.settle_upto(9);
        assert_eq!(s.told().freed, vec![(b, 2 * UNIT)]);
    }

    #[test]
    fn the_rest_number_counts_what_the_host_has_not_begun() {
        assert!(rest_number() >= crate::host::submissions().0);
    }
}

/// Whether `[at, at + len)` is streamed memory: the layer's arena where it replaces the
/// title's pager (`crate::pager`), else the title's pager's CPU window (`crate::streamed`).
fn in_streamed(at: usize, len: usize) -> bool {
    crate::pager::in_arena(at, len) || crate::streamed::in_cpu_window(at, len)
}
