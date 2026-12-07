//! Write-once stream windows, the counting step (`DARNER_STREAM_WINDOWS=count`;
//! any other value or unset: every entry returns at once). Nothing is made,
//! mapped or changed: this module only counts what reserved card buffers of
//! 4 GiB over the pager's card-facing window would hold, with 64 KiB tiles
//! mapped where placed final chunks lie, filled once at placement and
//! unmapped after release.
//!
//! `apps/darner`'s `stream_pager` detours tell it each placed physical chunk
//! ([`placed`]) and each release ([`released`]) as they tell
//! `crate::streamed`, also while `DARNER_STREAMED_FINAL` is off. A chunk is
//! kept by its window-A address (the map's), its tiles by their offset in
//! the window, the same in both windows (`crate::streamed::set_windows`).
//! The writes `crate::streamed::write_seen` sees end a chunk's finality as
//! they end a final range there ([`write_seen`]); the buffer lookups of
//! `crate::shadow` are counted by how they were answered ([`piece_answer`],
//! [`loose_answer`]). One line every 5 s ([`tick`]).
//!
//! **Filled, read by nothing** (`DARNER_STREAM_WINDOWS=fill`: all of the
//! above, and). The card side is made at the first accepted placement
//! ([`card`]): one reserved buffer (`crate::sparse`, class `Stream`) per
//! 4 GiB of the window, from its base, nothing mapped; reserved buffers
//! cost address space, not memory. An accepted chunk holds a span of its
//! buffer's 64 KiB chunks (`crate::sparse::Sparse::span`): a tile takes
//! heap memory when the first accepted chunk on it is placed and is mapped
//! at the next send; when the last one on it is released the span's drop
//! leaves it idle, and `crate::sparse::send` maps it to NULL some seconds
//! later and gives its memory back once the submissions running then have
//! finished (`crate::host::retire`). Past `DARNER_STREAM_WINDOWS_MB`
//! (default 2048) of tiles with accepted chunks a new chunk is refused
//! ("cap"). At placement the chunk's bytes are read from the title's memory
//! into upload memory on the placing thread ([`stage`]); `crate::host`'s
//! `pieces_send` takes the fills ([`take`]), then sends the tile mappings,
//! then the fills, then the submission's lists, on one queue. A write
//! `crate::streamed::write_seen` sees in an accepted chunk is seen before
//! it is made: its range is filled again from the title's memory one send
//! later, and the chunk stays accepted. Every N-th fill
//! (`DARNER_STREAM_WINDOWS_CHECK`, default 64, 0 off) reads up to 64 KiB of
//! what it wrote back and compares it with the title's memory once the
//! submission behind it has finished ([`compare_done`]). No lookup, view or
//! shader is pointed at the windows. The title's memory is only read.
//!
//! **Read by the card** (`DARNER_STREAM_WINDOWS=1`: all of fill, and). A
//! chunk answers once its first fill was sent ([`sent`], ahead of the lists
//! of that submission, on their queue) and while it is live and accepted,
//! if it is at most [`SEG`] bytes. A title buffer object whose memory lies
//! wholly inside such a chunk gets no piece (`crate::pieces::make` asks
//! [`binds`]): it keeps the title's address, and `crate::shadow`'s buffer
//! lookup answers that address with the window buffer over it ([`answer`],
//! [`copy_of`]: a copy the card owns, as a buffer of pieces is). Every other
//! object, and every object made before its chunk's fill was sent, gets a
//! piece as before (counted by why). The answers are kept beside the tiles
//! ([`Tiles`]), added and taken away under the book's lock and read under
//! their own read lock: a release takes its chunks away before the title's
//! function runs, so no lookup answers a chunk once its release was heard.
//! A lookup outside every answering chunk is answered as before (a title
//! address with no piece: from title memory). The tiles a list read stay
//! mapped until the submissions running at their unmapping have finished
//! (`crate::sparse`). A write seen in an answering chunk keeps it accepted
//! and answering and fills its range again (the fill slice's rule); a vertex
//! copy's fill ([`filled`]) goes up at the next send, as a piece's does.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use windows::Win32::Graphics::Direct3D12::{D3D12_RANGE, D3D12_RESOURCE_STATE_COMMON, ID3D12Resource};

/// `DARNER_STREAM_WINDOWS=count` (or `fill`, `1`): count and log. Read once.
#[inline]
pub fn counting() -> bool {
    crate::valued!("DARNER_STREAM_WINDOWS", bool, |v| matches!(v, Some("count" | "fill" | "1")))
}

/// `DARNER_STREAM_WINDOWS=fill` (or `1`): the windows are made, mapped and
/// filled. Read once and not open to `DARNER_AB`: card memory held by live
/// chunks would outlive a switch to off.
#[inline]
pub(crate) fn filling() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("DARNER_STREAM_WINDOWS").is_ok_and(|v| v == "fill" || v == "1"))
}

/// `DARNER_STREAM_WINDOWS=1`: filled, and buffers of streamed data are read
/// from the windows. Read once, not open to `DARNER_AB` (objects made
/// without a piece keep the title's address).
#[inline]
pub fn binding() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("DARNER_STREAM_WINDOWS").is_ok_and(|v| v == "1"))
}

/// The switch's value, for the log.
fn mode() -> &'static str {
    if binding() {
        "1"
    } else if filling() {
        "fill"
    } else {
        "count"
    }
}

/// `DARNER_STREAM_WINDOWS_MB`: the most bytes of tiles with accepted chunks
/// (default 2048 MB), in tiles.
fn cap_tiles() -> u64 {
    let mb = crate::valued!("DARNER_STREAM_WINDOWS_MB", u64, |v| v.and_then(|v| v.trim().parse().ok()).unwrap_or(2048));
    (mb << 20) / TILE as u64
}

/// `DARNER_STREAM_WINDOWS_CHECK`: every how many fills one is read back (64;
/// 0 none).
fn check_every() -> u64 {
    crate::valued!("DARNER_STREAM_WINDOWS_CHECK", u64, |v| v.and_then(|v| v.trim().parse().ok()).unwrap_or(64))
}

/// A tile of the windows: the card's mapping granule.
const TILE: usize = 64 << 10;
/// The reserved buffers' size: a chunk crossing a multiple of it (from the
/// window's base) would stay a piece.
const LINE: usize = 4 << 30;
/// Chunks below this come from the tiny slab, whose 4 KiB blocks go back to
/// the pager only when they empty.
const TINY: usize = 0x801;
/// The most tiles counted (64 GiB of window); a chunk past them is "other".
const MAX_TILES: usize = 1 << 20;
/// The windows' copies for lookups ([`copy_of`]) begin every `SEG` bytes of
/// a window and reach `2 * SEG` (cut at their buffer's end): a chunk of at
/// most `SEG` bytes lies to its end in the copy of any address inside it.
/// Longer chunks do not answer. (A copy of a whole 4 GiB buffer would keep
/// 8 MB of page marks on the host for nothing.)
const SEG: usize = 128 << 20;

/// Why a live placed chunk would get no window (it stays a piece).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    /// It crosses a 4 GiB line of the window.
    Crossing = 0,
    /// Under 0x801 bytes: the tiny slab's.
    Tiny,
    /// Written after its placement (not final any more).
    NotFinal,
    /// Shaders' writes were put back into it: the card writes it.
    CardWritable,
    /// Its tiles would take the mapped tiles past `DARNER_STREAM_WINDOWS_MB`
    /// (fill only).
    Cap,
    /// Not wholly in the window (or past the tiles counted); with fill, no
    /// card memory or window buffer for it.
    Other,
}

const REASONS: [&str; 6] = [
    "crossing a 4 GiB line",
    "under 0x801 bytes",
    "not final (written after placement)",
    "card-writable (shader writes put back)",
    "cap",
    "other (not wholly in the window, or no card memory)",
];

/// The window buffer of window offset `o` and the offset in it.
#[inline]
fn window_of(o: usize) -> (usize, usize) {
    (o / LINE, o % LINE)
}

/// Whether `len` bytes from window offset `o` cross a 4 GiB line.
#[inline]
fn crosses(o: usize, len: usize) -> bool {
    len != 0 && o / LINE != (o + len - 1) / LINE
}

/// The copies of a window of `size` bytes: [`SEG`] apart, in each of the two
/// windows (A's first).
fn copies_of(size: usize) -> usize {
    2 * size.div_ceil(SEG)
}

/// Copy `key` of a window of `size` bytes: which window (0 A, 1 B), its
/// window buffer, the offset in that buffer, its offset in the window, its
/// bytes (to `2 * SEG`, cut at the buffer's end).
fn copy_span(key: usize, size: usize) -> Option<(usize, usize, usize, usize, usize)> {
    let segs = size.div_ceil(SEG);
    let (form, k) = (key / segs.max(1), key % segs.max(1));
    if form > 1 || segs == 0 {
        return None;
    }
    let o = k * SEG;
    let (w, off) = window_of(o);
    let end = ((w + 1) * LINE).min(size);
    Some((form, w, off, o, (end - o).min(2 * SEG)))
}

/// The windows and the live placed chunks on each tile, read without a lock
/// by [`loose_answer`] and [`write_seen`]; and the chunks that answer
/// lookups (`DARNER_STREAM_WINDOWS=1`), read by [`answer`]. Made once.
pub(crate) struct Tiles {
    cpu: usize,
    gpu: usize,
    size: usize,
    live: Box<[AtomicU32]>,
    /// Answering chunks on each tile: a lookup on a tile with none takes no
    /// lock.
    answering: Box<[AtomicU32]>,
    /// The answering chunks: their offsets in the window, start to end.
    answers: RwLock<BTreeMap<usize, usize>>,
}

impl Tiles {
    pub(crate) fn new(cpu: usize, gpu: usize, size: usize) -> Self {
        let n = size.div_ceil(TILE).min(MAX_TILES);
        Self {
            cpu,
            gpu,
            size,
            live: (0..n).map(|_| AtomicU32::new(0)).collect(),
            answering: (0..n).map(|_| AtomicU32::new(0)).collect(),
            answers: RwLock::new(BTreeMap::new()),
        }
    }

    /// The offset in the window of `at`, in either window.
    fn offset(&self, at: usize) -> Option<usize> {
        self.offset_in(at).map(|(o, _)| o)
    }

    /// The offset in the window of `at` and which window (0 A, 1 B).
    fn offset_in(&self, at: usize) -> Option<(usize, usize)> {
        if at >= self.cpu && at - self.cpu < self.size {
            Some((at - self.cpu, 0))
        } else if at >= self.gpu && at - self.gpu < self.size {
            Some((at - self.gpu, 1))
        } else {
            None
        }
    }

    /// The chunk at window offsets `[o, e)` answers lookups from now on
    /// (`up`), or no more. Called under the book's lock; the map first, so a
    /// lookup that sees the tile's count finds it (and one that does not is
    /// answered as before).
    fn answer(&self, o: usize, e: usize, up: bool) {
        {
            let mut answers = self.answers.write().unwrap_or_else(|e| e.into_inner());
            if up {
                answers.insert(o, e);
            } else {
                answers.remove(&o);
            }
        }
        let (a, b) = (o / TILE, e.div_ceil(TILE).min(self.answering.len()));
        for n in self.answering.get(a..b).into_iter().flatten() {
            if up {
                n.fetch_add(1, Ordering::Release);
            } else {
                n.fetch_sub(1, Ordering::Release);
            }
        }
    }

    /// The copy ([`copy_of`]) answering `[at, at + len)`, if it lies wholly
    /// inside one answering chunk.
    fn answers_at(&self, at: usize, len: usize) -> Option<usize> {
        let (o, form) = self.offset_in(at)?;
        if self.answering.get(o / TILE)?.load(Ordering::Acquire) == 0 {
            return None;
        }
        let end = o.checked_add(len.max(1))?;
        let answers = self.answers.read().unwrap_or_else(|e| e.into_inner());
        answers.range(..=o).next_back().filter(|&(_, &e)| end <= e)?;
        Some(form * self.size.div_ceil(SEG) + o / SEG)
    }

    /// Whether a live placed chunk lies on the tile of `at` (either window).
    fn on_live(&self, at: usize) -> bool {
        self.offset(at).and_then(|o| self.live.get(o / TILE)).is_some_and(|n| n.load(Ordering::Relaxed) != 0)
    }
}

/// A live placed chunk: its end (window A), why it would get no window; with
/// fill, its placement's number, the writes seen in it, and the span of its
/// window buffer's tiles it holds; whether its first fill was sent, and
/// whether it answers lookups (`DARNER_STREAM_WINDOWS=1`).
struct Entry {
    end: usize,
    refused: Option<Refused>,
    serial: u64,
    writes: u32,
    span: Option<crate::sparse::Span>,
    sent: bool,
    answered: bool,
}

/// Why a buffer object in the window gets a piece and not the window
/// ([`Book::object`]): a [`Refused`] of its chunk, or one of these.
const NOT_SENT: usize = 6;
const NOT_INSIDE: usize = 7;
const TOO_LONG: usize = 8;
/// [`OBJECTS`]' slot of the objects answered by the window.
const BY_WINDOW: usize = 9;

const PIECE_REASONS: [&str; 9] = [
    "crossing a 4 GiB line",
    "under 0x801 bytes",
    "not final",
    "card-writable",
    "cap",
    "other",
    "first fill not sent yet",
    "not inside one live chunk",
    "chunk over 128 MiB",
];

/// Event kinds counted per frame: chunks placed, released, tile mapping
/// changes (the book's); fills sent, tiles mapped or unmapped on the queue.
const PLACED: usize = 0;
const RELEASED: usize = 1;
const MAP_CHANGES: usize = 2;
const FILLS: usize = 3;
const QUEUE_MAPS: usize = 4;
const KINDS: usize = 5;

/// A fill waiting for the next send: `len` bytes from `from` (window A) of
/// the chunk at `start` of placement `serial`; its bytes in upload memory,
/// or for a write seen, none yet: read at the second send from now
/// (`sends` counts them). `first`: the chunk's fill at its placement.
struct Pending {
    start: usize,
    serial: u64,
    from: usize,
    len: usize,
    staged: Option<(Arc<Block>, u64)>,
    sends: u8,
    first: bool,
}

/// The live placed chunks and their tiles.
pub(crate) struct Book {
    tiles: &'static Tiles,
    /// Accepted chunks (no [`Refused`]) on each tile: a tile is mapped while
    /// this is not 0.
    mapped: Box<[u32]>,
    chunks: BTreeMap<usize, Entry>,
    /// Live chunks and bytes.
    live: (u64, u64),
    /// Tiles with a live chunk on them, with more than one, mapped.
    covered: u64,
    shared: u64,
    mapped_tiles: u64,
    /// Live refused chunks and bytes by [`Refused`].
    refused: [(u64, u64); 6],
    /// The frame the counts of `now` are of; per event kind: this frame's
    /// count, the period's most in a frame and sum.
    frame: u64,
    now: [u64; KINDS],
    max: [u64; KINDS],
    sum: [u64; KINDS],
    /// Since the last line: bytes placed, chunks replaced by a placement over
    /// them, writes that ended a final chunk (with fill: writes into an
    /// accepted chunk, filled again), chunks refused by the cap.
    placed_bytes: u64,
    replaced: u64,
    writes: u64,
    capped: u64,
    /// Fill: the most mapped tiles (`None`: counting only), the next
    /// placement's number, the fills waiting for the next send.
    cap: Option<u64>,
    serial: u64,
    pending: Vec<Pending>,
    /// `DARNER_STREAM_WINDOWS=1`: chunks whose first fill was sent answer
    /// lookups.
    answering: bool,
}

impl Book {
    /// `cap`: the most tiles with accepted chunks, with fill; `None` counts.
    pub(crate) fn new(tiles: &'static Tiles, cap: Option<u64>) -> Self {
        Self {
            tiles,
            mapped: vec![0; tiles.live.len()].into_boxed_slice(),
            chunks: BTreeMap::new(),
            live: (0, 0),
            covered: 0,
            shared: 0,
            mapped_tiles: 0,
            refused: [(0, 0); 6],
            frame: 0,
            now: [0; KINDS],
            max: [0; KINDS],
            sum: [0; KINDS],
            placed_bytes: 0,
            replaced: 0,
            writes: 0,
            capped: 0,
            cap,
            serial: 0,
            pending: Vec::new(),
            answering: false,
        }
    }

    fn event(&mut self, kind: usize, n: u64, frame: u64) {
        if frame != self.frame {
            for i in 0..KINDS {
                self.max[i] = self.max[i].max(self.now[i]);
            }
            self.now = [0; KINDS];
            self.frame = frame;
        }
        self.now[kind] += n;
        self.sum[kind] += n;
    }

    /// The tiles of `[from, to)` (window A), if wholly in the tiles counted.
    fn span(&self, from: usize, to: usize) -> Option<(usize, usize)> {
        let t = self.tiles;
        let o = from.checked_sub(t.cpu)?;
        let e = to - t.cpu;
        (e <= t.size && e.div_ceil(TILE) <= t.live.len()).then(|| (o / TILE, e.div_ceil(TILE)))
    }

    /// Adds (`up`) or takes away the live chunk `[from, to)` on its tiles.
    fn live_tiles(&mut self, from: usize, to: usize, up: bool) {
        let Some((a, b)) = self.span(from, to) else { return };
        for n in &self.tiles.live[a..b] {
            if up {
                match n.fetch_add(1, Ordering::Relaxed) {
                    0 => self.covered += 1,
                    1 => self.shared += 1,
                    _ => {}
                }
            } else {
                match n.fetch_sub(1, Ordering::Relaxed) {
                    1 => self.covered -= 1,
                    2 => self.shared -= 1,
                    _ => {}
                }
            }
        }
    }

    /// Adds (`up`) or takes away the accepted chunk `[from, to)` on its
    /// tiles' mappings; how many tiles were mapped or unmapped.
    fn map_tiles(&mut self, from: usize, to: usize, up: bool) -> u64 {
        let Some((a, b)) = self.span(from, to) else { return 0 };
        let mut changes = 0;
        for m in &mut self.mapped[a..b] {
            if up {
                *m += 1;
                if *m == 1 {
                    changes += 1;
                }
            } else {
                *m -= 1;
                if *m == 0 {
                    changes += 1;
                }
            }
        }
        if up {
            self.mapped_tiles += changes;
        } else {
            self.mapped_tiles -= changes;
        }
        changes
    }

    /// Why `[from, to)` would get no window when placed (the cap counts the
    /// tiles it would add to those mapped).
    fn refusal(&self, from: usize, to: usize) -> Option<Refused> {
        let o = from.wrapping_sub(self.tiles.cpu);
        let Some((a, b)) = self.span(from, to) else { return Some(Refused::Other) };
        if to - from < TINY {
            Some(Refused::Tiny)
        } else if crosses(o, to - from) {
            Some(Refused::Crossing)
        } else if let Some(cap) = self.cap
            && self.mapped_tiles + self.mapped[a..b].iter().filter(|&&m| m == 0).count() as u64 > cap
        {
            Some(Refused::Cap)
        } else {
            None
        }
    }

    /// The accepted chunk at `start` gets no window after all (`why`): its
    /// tiles' mappings go, and its span with them.
    fn refuse(&mut self, start: usize, why: Refused, frame: u64) {
        let Some(e) = self.chunks.get_mut(&start) else { return };
        if e.refused.is_some() {
            return;
        }
        e.refused = Some(why);
        let end = e.end;
        let span = e.span.take();
        if std::mem::take(&mut e.answered) {
            self.tiles.answer(start - self.tiles.cpu, end - self.tiles.cpu, false);
        }
        self.refused[why as usize].0 += 1;
        self.refused[why as usize].1 += (end - start) as u64;
        let n = self.map_tiles(start, end, false);
        self.event(MAP_CHANGES, n, frame);
        drop(span);
    }

    fn take_out(&mut self, start: usize, frame: u64) {
        let Some(e) = self.chunks.remove(&start) else { return };
        if e.answered {
            self.tiles.answer(start - self.tiles.cpu, e.end - self.tiles.cpu, false);
        }
        let len = (e.end - start) as u64;
        self.live.0 -= 1;
        self.live.1 -= len;
        if let Some(r) = e.refused {
            self.refused[r as usize].0 -= 1;
            self.refused[r as usize].1 -= len;
        } else {
            let n = self.map_tiles(start, e.end, false);
            self.event(MAP_CHANGES, n, frame);
        }
        self.live_tiles(start, e.end, false);
    }

    /// The starts of the live chunks overlapping `[from, to)`.
    fn over(&self, from: usize, to: usize) -> Vec<usize> {
        // The chunks are apart: the scan stops at the first one ending at or
        // before `from`.
        self.chunks.range(..to).rev().take_while(|&(_, e)| e.end > from).map(|(&s, _)| s).collect()
    }

    /// A physical chunk `[at, at + size)` (window A) was placed, in place of
    /// the live chunks it overlaps. Its placement's number if it is
    /// accepted.
    pub(crate) fn place(&mut self, at: usize, size: usize, frame: u64) -> Option<u64> {
        let end = at.checked_add(size).filter(|_| at != 0 && size != 0)?;
        for s in self.over(at, end) {
            self.take_out(s, frame);
            self.replaced += 1;
        }
        let refused = self.refusal(at, end);
        self.serial += 1;
        let serial = self.serial;
        self.chunks.insert(at, Entry { end, refused, serial, writes: 0, span: None, sent: false, answered: false });
        self.live.0 += 1;
        self.live.1 += size as u64;
        self.placed_bytes += size as u64;
        self.live_tiles(at, end, true);
        self.event(PLACED, 1, frame);
        if let Some(r) = refused {
            self.refused[r as usize].0 += 1;
            self.refused[r as usize].1 += size as u64;
            if r == Refused::Cap {
                self.capped += 1;
            }
            None
        } else {
            let n = self.map_tiles(at, end, true);
            self.event(MAP_CHANGES, n, frame);
            Some(serial)
        }
    }

    /// The live accepted chunk at `start`, of placement `serial`.
    fn accepted(&mut self, start: usize, serial: u64) -> Option<&mut Entry> {
        self.chunks.get_mut(&start).filter(|e| e.serial == serial && e.refused.is_none())
    }

    /// The first fill of the chunk at `start` (placement `serial`) was sent
    /// ahead of a submission's lists: with `answering`, the chunk answers
    /// lookups from now on if it is still live and accepted and at most
    /// [`SEG`] bytes. (Only a chunk with its span has a fill taken.)
    fn first_sent(&mut self, start: usize, serial: u64) {
        let (answering, tiles) = (self.answering, self.tiles);
        let Some(e) = self.accepted(start, serial) else { return };
        if e.sent {
            return;
        }
        e.sent = true;
        if answering && e.end - start <= SEG {
            e.answered = true;
            tiles.answer(start - tiles.cpu, e.end - tiles.cpu, true);
        }
    }

    /// Whether a buffer object over `[from, to)` (window A) is answered by
    /// the window ([`binds`]): `Err` with why not ([`PIECE_REASONS`]).
    fn object(&self, from: usize, to: usize) -> Result<(), usize> {
        let Some((_, e)) = self.chunks.range(..=from).next_back().filter(|(_, e)| e.end >= to.max(from + 1)) else {
            return Err(NOT_INSIDE);
        };
        if let Some(r) = e.refused {
            Err(r as usize)
        } else if e.answered {
            Ok(())
        } else if !e.sent {
            Err(NOT_SENT)
        } else {
            Err(TOO_LONG)
        }
    }

    /// `[at, at + size)` (window A) goes back to the pager: the live chunks
    /// on it end.
    pub(crate) fn release(&mut self, at: usize, size: usize, frame: u64) {
        let over = self.over(at, at.saturating_add(size.max(1)));
        let n = over.len() as u64;
        for s in over {
            self.take_out(s, frame);
        }
        if n != 0 {
            self.event(RELEASED, n, frame);
        }
    }

    /// A write into `[from, to)` (window A): the accepted chunks on it are
    /// final no more; with fill they stay accepted and the part written is
    /// filled again (one fill waiting per chunk, grown to hold each write).
    fn written(&mut self, from: usize, to: usize, card: bool, frame: u64) {
        let why = if card { Refused::CardWritable } else { Refused::NotFinal };
        for s in self.over(from, to) {
            let Some(e) = self.chunks.get_mut(&s) else { continue };
            if e.refused.is_some() {
                continue;
            }
            self.writes += 1;
            if self.cap.is_none() {
                self.refuse(s, why, frame);
                continue;
            }
            e.writes = e.writes.wrapping_add(1);
            let (serial, a, b) = (e.serial, from.max(s), to.min(e.end));
            match self.pending.iter_mut().rev().take(8).find(|p| p.start == s && p.serial == serial && p.staged.is_none()) {
                Some(p) => {
                    let end = (p.from + p.len).max(b);
                    p.from = p.from.min(a);
                    p.len = end - p.from;
                    p.sends = 0;
                }
                None => self.pending.push(Pending { start: s, serial, from: a, len: b - a, staged: None, sends: 0, first: false }),
            }
        }
    }
}

static TILES: OnceLock<Tiles> = OnceLock::new();
static BOOK: Mutex<Option<Book>> = Mutex::new(None);

/// The book, made at the first use once the windows are told.
fn with_book<R>(f: impl FnOnce(&mut Book) -> R) -> Option<R> {
    let mut book = BOOK.lock().unwrap_or_else(|e| e.into_inner());
    if book.is_none() {
        let w = crate::streamed::windows()?;
        let cap = filling().then(cap_tiles);
        let mut b = Book::new(TILES.get_or_init(|| Tiles::new(w.cpu, w.gpu, w.size)), cap);
        b.answering = binding();
        *book = Some(b);
    }
    book.as_mut().map(f)
}

/// Counting or filling.
#[inline]
fn on() -> bool {
    counting() || filling()
}

// ---- the card side (fill) ----

/// The window buffers: one reserved buffer per 4 GiB of the window, from its
/// base.
struct Card {
    buffers: Vec<Arc<crate::sparse::Sparse>>,
}

static CARD: OnceLock<Option<Card>> = OnceLock::new();

/// The window buffers, made at the first call (the first accepted placement,
/// under the book's lock): `None` for good where the host has no device yet
/// at that time, its tiled resources tier is below 2, or a buffer cannot be
/// made (said once): every accepted chunk is then refused ("other").
fn card() -> Option<&'static Card> {
    CARD.get_or_init(|| {
        let made = (|| {
            let t = TILES.get()?;
            crate::host::host()?;
            let mut buffers = Vec::new();
            for i in 0..t.size.div_ceil(LINE) {
                let size = (t.size - i * LINE).min(LINE) as u64;
                let b = crate::sparse::Sparse::new(size, TILE as u64, D3D12_RESOURCE_STATE_COMMON, crate::sparse::Class::Stream)?;
                crate::host::name(b.resource(), || format!("stream window {i} (title window offset {:#x})", i * LINE));
                buffers.push(b);
            }
            Some(Card { buffers })
        })();
        match &made {
            Some(c) => tracing::info!(
                buffers = c.buffers.len(),
                "stream windows (DARNER_STREAM_WINDOWS={}): reserved buffers made over the title's card-facing window",
                mode()
            ),
            None => tracing::warn!(
                "stream windows (DARNER_STREAM_WINDOWS={}): no window buffers (no device, tiled resources below tier 2, or \
                 a reserved buffer refused): every chunk is refused",
                mode()
            ),
        }
        made
    })
    .as_ref()
}

/// The accepted chunk at `start` takes the span of its tiles in its window
/// buffer (memory for those that had none). False where it cannot.
fn attach(b: &mut Book, start: usize) -> bool {
    let cpu = b.tiles.cpu;
    let Some(e) = b.chunks.get_mut(&start) else { return false };
    let (w, off) = window_of(start - cpu);
    let Some(buffer) = card().and_then(|c| c.buffers.get(w)) else { return false };
    e.span = buffer.span(off as u64, (e.end - start) as u64);
    e.span.is_some()
}

/// Upload memory: blocks of [`BLOCK`] cut in turn, a chunk of more than a
/// quarter of one in a block of its own. A block goes when the last fill cut
/// from it has run (`crate::host::retire`); up to two spare ones are kept.
const BLOCK: u64 = 32 << 20;

pub(crate) struct Block {
    buffer: Option<ID3D12Resource>,
    data: *mut u8,
    size: u64,
}

// SAFETY: a D3D12 buffer (free-threaded) and its persistent mapping; the
// bytes at `data` are written only through cuts handed out once each.
unsafe impl Send for Block {}
// SAFETY: as above.
unsafe impl Sync for Block {}

/// Bytes of upload memory alive (spare blocks with them).
static UPLOAD_BYTES: AtomicU64 = AtomicU64::new(0);
static SPARE: Mutex<Vec<(ID3D12Resource, usize)>> = Mutex::new(Vec::new());
/// The block being cut, and its bytes cut.
static CURRENT: Mutex<Option<(Arc<Block>, u64)>> = Mutex::new(None);

impl Drop for Block {
    fn drop(&mut self) {
        let Some(buffer) = self.buffer.take() else { return };
        if self.size == BLOCK {
            let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
            if spare.len() < 2 {
                spare.push((buffer, self.data as usize));
                return;
            }
        }
        UPLOAD_BYTES.fetch_sub(self.size, Ordering::Relaxed);
    }
}

/// A block of `size` bytes: a spare one, or a new one (made with no lock
/// of ours held).
fn block(size: u64) -> Option<Arc<Block>> {
    if size == BLOCK
        && let Some((buffer, data)) = SPARE.lock().unwrap_or_else(|e| e.into_inner()).pop()
    {
        return Some(Arc::new(Block { buffer: Some(buffer), data: data as *mut u8, size }));
    }
    let (buffer, data) = crate::host::host()?.upload_buffer_own(size)?;
    crate::host::name(&buffer, || "the stream windows' upload memory".into());
    UPLOAD_BYTES.fetch_add(size, Ordering::Relaxed);
    Some(Arc::new(Block { buffer: Some(buffer), data, size }))
}

/// `len` bytes of upload memory: the block and the offset in it.
fn upload(len: usize) -> Option<(Arc<Block>, u64)> {
    let need = (len as u64).next_multiple_of(256);
    if need > BLOCK / 4 {
        return Some((block(need.next_multiple_of(TILE as u64))?, 0));
    }
    {
        let mut current = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((b, used)) = current.as_mut()
            && *used + need <= b.size
        {
            let at = *used;
            *used += need;
            return Some((b.clone(), at));
        }
    }
    let fresh = block(BLOCK)?;
    *CURRENT.lock().unwrap_or_else(|e| e.into_inner()) = Some((fresh.clone(), need));
    Some((fresh, 0))
}

/// The `len` bytes of the title's memory at `from` read into upload memory;
/// `None` (counted) where a page of them cannot be read or no upload memory
/// is had.
fn stage(from: usize, len: usize) -> Option<(Arc<Block>, u64)> {
    let Some((b, at)) = upload(len) else {
        COUNTS[NO_UPLOAD].fetch_add(1, Ordering::Relaxed);
        return None;
    };
    // SAFETY: a cut of `len` bytes of a live, mapped upload buffer, handed
    // out to this call only.
    let to = unsafe { std::slice::from_raw_parts_mut(b.data.add(at as usize), len) };
    if !crate::host::read_into(from as *const u8, to) {
        COUNTS[UNREADABLE].fetch_add(1, Ordering::Relaxed);
        return None;
    }
    Some((b, at))
}

/// Since the last line: bytes filled, fills dropped for a page that could not
/// be read or for want of upload memory, checks done, checks passed over (the
/// chunk released or written since), mismatches (the last since the start).
static COUNTS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
const FILLED_BYTES: usize = 0;
const UNREADABLE: usize = 1;
const NO_UPLOAD: usize = 2;
const CHECKED: usize = 3;
const PASSED_OVER: usize = 4;
const MISMATCHES: usize = 5;

/// A copy into a window buffer, for `crate::host`.
pub(crate) struct Fill {
    pub(crate) to: ID3D12Resource,
    pub(crate) at: u64,
    pub(crate) from: ID3D12Resource,
    pub(crate) offset: u64,
    pub(crate) len: u64,
}

/// A read-back of `len` bytes at `at` of `window` into `back`, after the
/// fills of the same list; compared with the title's `len` bytes at `cpu`
/// once submission `number` has finished, if the chunk at `start` is still
/// that of placement `serial` with `writes` writes seen.
pub(crate) struct Probe {
    pub(crate) window: ID3D12Resource,
    pub(crate) at: u64,
    pub(crate) len: u64,
    pub(crate) back: ID3D12Resource,
    cpu: usize,
    start: usize,
    serial: u64,
    writes: u32,
    number: u64,
}

/// What a send takes ([`take`]): the copies, the read-backs after them, and
/// the upload memory they read (kept until they have run); the chunks
/// (start, placement) whose first fill is among the copies.
pub(crate) struct Batch {
    pub(crate) copies: Vec<Fill>,
    pub(crate) probes: Vec<Probe>,
    uploads: Vec<Arc<Block>>,
    firsts: Vec<(usize, u64)>,
}

/// Read-backs sent, waiting for their submission to finish.
static PROBES: Mutex<Vec<Probe>> = Mutex::new(Vec::new());
/// Fills sent since the start (every N-th is read back).
static FILLS_SENT: AtomicU64 = AtomicU64::new(0);

/// The fills waiting, for the send ahead of the next submission's lists
/// (`crate::host`'s `pieces_send`), taken before the tile mappings are sent:
/// a fill is queued only after its chunk took its span, so the mapping of
/// every tile it writes goes out in that send. Fills of chunks released or
/// placed again since are dropped; a write's fill waits one send more, then
/// reads its bytes here. Read-backs whose submission finished are compared
/// first.
pub(crate) fn take() -> Option<Batch> {
    if !filling() {
        return None;
    }
    compare_done();
    let card = CARD.get()?.as_ref()?;
    let frame = crate::frame::current();
    let every = check_every();
    let host = crate::host::host()?;
    with_book(|b| {
        let mut batch = Batch { copies: Vec::new(), probes: Vec::new(), uploads: Vec::new(), firsts: Vec::new() };
        let cpu = b.tiles.cpu;
        let mut later = Vec::new();
        let mut filled = 0;
        for mut p in std::mem::take(&mut b.pending) {
            let Some(e) = b.accepted(p.start, p.serial) else { continue };
            if e.span.is_none() {
                continue;
            }
            let writes = e.writes;
            let staged = match p.staged.take() {
                Some(s) => s,
                None if p.sends == 0 => {
                    p.sends = 1;
                    later.push(p);
                    continue;
                }
                None => match stage(p.from, p.len) {
                    Some(s) => s,
                    None => continue,
                },
            };
            let (w, off) = window_of(p.from - cpu);
            let Some(window) = card.buffers.get(w) else { continue };
            let (block, offset) = staged;
            let Some(from) = block.buffer.clone() else { continue };
            batch.copies.push(Fill { to: window.resource().clone(), at: off as u64, from, offset, len: p.len as u64 });
            batch.uploads.push(block);
            if p.first {
                batch.firsts.push((p.start, p.serial));
            }
            COUNTS[FILLED_BYTES].fetch_add(p.len as u64, Ordering::Relaxed);
            filled += 1;
            let n = FILLS_SENT.fetch_add(1, Ordering::Relaxed);
            if every != 0 && n % every == 0 {
                let len = p.len.min(TILE) as u64;
                if let Some(back) = host.read_back_buffer(len) {
                    batch.probes.push(Probe {
                        window: window.resource().clone(),
                        at: off as u64,
                        len,
                        back,
                        cpu: p.from,
                        start: p.start,
                        serial: p.serial,
                        writes,
                        number: 0,
                    });
                }
            }
        }
        b.pending = later;
        b.event(FILLS, filled, frame);
        batch
    })
}

/// A batch was sent ahead of submission `number` (a failure to send is
/// fatal): its read-backs wait for that submission, its upload memory is let
/// go once it has finished; the chunks whose first fill it held answer
/// lookups from now on (`DARNER_STREAM_WINDOWS=1`): every list that can
/// read them is sent after this one on the same queue. The tiles mapped and
/// unmapped on the queue in that send are counted to this frame.
pub(crate) fn sent(batch: Batch, number: u64) {
    let Batch { copies, probes, uploads, firsts } = batch;
    let c = crate::sparse::counts(crate::sparse::Class::Stream);
    let frame = crate::frame::current();
    with_book(|b| {
        b.event(QUEUE_MAPS, c.maps + c.unmaps, frame);
        for (start, serial) in firsts {
            b.first_sent(start, serial);
        }
    });
    if !probes.is_empty() {
        PROBES.lock().unwrap_or_else(|e| e.into_inner()).extend(probes.into_iter().map(|p| Probe { number, ..p }));
    }
    crate::host::retire((copies, uploads));
}

/// The first mismatches are said (three).
static SAID_MISMATCHES: AtomicU32 = AtomicU32::new(0);

/// The read-backs whose submission has finished, compared with the title's
/// memory under the book's lock (a release waits for it, so the chunk's
/// memory stays placed): passed over where the chunk was released, placed
/// again or written since its fill was taken.
fn compare_done() {
    let finished = crate::host::submissions().1;
    let done: Vec<Probe> = {
        let mut probes = PROBES.lock().unwrap_or_else(|e| e.into_inner());
        if probes.is_empty() {
            return;
        }
        let (done, waiting) = std::mem::take(&mut *probes).into_iter().partition(|p| p.number <= finished);
        *probes = waiting;
        done
    };
    let mut title = Vec::new();
    for p in done {
        let len = p.len as usize;
        let mut mapped: *mut std::ffi::c_void = std::ptr::null_mut();
        // SAFETY: a read-back buffer of `len` bytes or more, written by a list
        // that has run.
        if unsafe { p.back.Map(0, Some(&D3D12_RANGE { Begin: 0, End: len }), Some(&mut mapped)) }.is_err() || mapped.is_null() {
            COUNTS[PASSED_OVER].fetch_add(1, Ordering::Relaxed);
            continue;
        }
        // SAFETY: mapped, `len` bytes.
        let card = unsafe { std::slice::from_raw_parts(mapped as *const u8, len) };
        let same = with_book(|b| {
            b.accepted(p.start, p.serial).filter(|e| e.writes == p.writes)?;
            title.clear();
            title.resize(len, 0);
            crate::host::read_into(p.cpu as *const u8, &mut title).then(|| title.as_slice() == card)
        })
        .flatten();
        match same {
            None => {
                COUNTS[PASSED_OVER].fetch_add(1, Ordering::Relaxed);
            }
            Some(true) => {
                COUNTS[CHECKED].fetch_add(1, Ordering::Relaxed);
            }
            Some(false) => {
                COUNTS[CHECKED].fetch_add(1, Ordering::Relaxed);
                COUNTS[MISMATCHES].fetch_add(1, Ordering::Relaxed);
                if SAID_MISMATCHES.fetch_add(1, Ordering::Relaxed) < 3 {
                    let at = (0..len).find(|&i| title[i] != card[i]).unwrap_or(0) & !3;
                    let dword = |s: &[u8]| s.get(at..at + 4).map_or(0, |d| u32::from_le_bytes([d[0], d[1], d[2], d[3]]));
                    tracing::warn!(
                        chunk = format_args!("{:#x}", p.start),
                        offset = format_args!("{:#x}", p.cpu - p.start + at),
                        title = format_args!("{:#010x}", dword(&title)),
                        card = format_args!("{:#010x}", dword(card)),
                        "stream windows (DARNER_STREAM_WINDOWS={}): a read-back differs from the title's memory (the first \
                         three are said)",
                        mode()
                    );
                }
            }
        }
        // SAFETY: mapped above; nothing written.
        unsafe { p.back.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 })) };
    }
}

/// The title placed a resource whose physical chunks are `chunks` (window
/// A, bytes). Called by the front end's detour after the title's function.
/// With fill, each accepted chunk takes its tiles under the book's lock and
/// its bytes are read into upload memory with the lock let go; its fill
/// waits for the next send unless the chunk went meanwhile.
pub fn placed(chunks: &[(usize, usize)]) {
    if !on() {
        return;
    }
    let frame = crate::frame::current();
    let fill = filling();
    let Some(accepted) = with_book(|b| {
        let mut accepted = Vec::new();
        for &(at, size) in chunks {
            let Some(serial) = b.place(at, size, frame) else { continue };
            if !fill {
                continue;
            }
            if attach(b, at) {
                accepted.push((at, size, serial));
            } else {
                b.refuse(at, Refused::Other, frame);
            }
        }
        accepted
    }) else {
        return;
    };
    if accepted.is_empty() {
        return;
    }
    let staged: Vec<_> = accepted.into_iter().filter_map(|(at, size, serial)| Some((at, size, serial, stage(at, size)?))).collect();
    with_book(|b| {
        for (at, size, serial, s) in staged {
            if b.accepted(at, serial).is_some() {
                b.pending.push(Pending { start: at, serial, from: at, len: size, staged: Some(s), sends: 0, first: true });
            }
        }
    });
}

/// The physical chunk at `at` (window A), `size` bytes, goes back to the
/// pager. Called by the front end's detours before the title's function.
pub fn released(at: usize, size: usize) {
    if !on() || at == 0 {
        return;
    }
    let frame = crate::frame::current();
    with_book(|b| b.release(at, size, frame));
}

/// A write into title memory `[at, at + len)` (either window) seen by
/// `crate::streamed::write_seen`; `card`: what shaders wrote, put back.
/// Takes the book's lock only if a live placed chunk lies on its tiles;
/// nothing else is taken under it.
#[inline]
pub(crate) fn write_seen(at: usize, len: usize, card: bool) {
    if !on() || len == 0 {
        return;
    }
    let Some(t) = TILES.get() else { return };
    let to = at.saturating_add(len);
    // The part in each window, moved to window A.
    let parts = [(t.cpu, t.cpu), (t.gpu, t.cpu)].map(|(base, a)| {
        let (lo, hi) = (at.max(base), to.min(base.saturating_add(t.size)));
        (lo < hi).then(|| (lo - base + a, hi - base + a))
    });
    // A write of up to 64 tiles on none: no lock.
    let live = |&(a, b): &(usize, usize)| {
        (b - a) / TILE >= 64 || (a..b).step_by(TILE).chain([b - 1]).any(|x| t.on_live(x))
    };
    if !parts.iter().flatten().any(live) {
        return;
    }
    let frame = crate::frame::current();
    with_book(|b| {
        for &(from, to) in parts.iter().flatten() {
            b.written(from, to, card, frame);
        }
    });
}

/// Buffer objects made in the window since the last line, by why they got a
/// piece ([`PIECE_REASONS`]), and those the window answers ([`BY_WINDOW`]).
static OBJECTS: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];

/// `crate::pieces::make`: whether the title's buffer object over `len` bytes
/// at `system` (window A) is read from the window and gets no piece
/// (`DARNER_STREAM_WINDOWS=1`): its bytes lie wholly inside one live,
/// accepted chunk whose first fill was sent. Counted by why not. Takes the
/// book's lock (a making, not a lookup).
pub(crate) fn binds(system: usize, len: usize) -> bool {
    if !binding() {
        return false;
    }
    let Some(t) = TILES.get() else { return false };
    if t.offset_in(system).is_none_or(|(_, form)| form != 0) {
        return false;
    }
    let Some(to) = system.checked_add(len.max(1)) else { return false };
    let Some(r) = with_book(|b| b.object(system, to)) else { return false };
    OBJECTS[r.err().unwrap_or(BY_WINDOW)].fetch_add(1, Ordering::Relaxed);
    r.is_ok()
}

/// `crate::shadow`'s buffer lookup of `[address, address + len)` (either
/// window; `len` 0 or 1: one byte): the key of the window's copy
/// ([`copy_of`]) that answers it, if it lies wholly inside one answering
/// chunk (`DARNER_STREAM_WINDOWS=1`). No lock unless a chunk answers on the
/// address's tile.
#[inline]
pub(crate) fn answer(address: u64, len: u64) -> Option<usize> {
    if !binding() {
        return None;
    }
    let key = TILES.get()?.answers_at(address as usize, len as usize)?;
    LOOKUPS[3].fetch_add(1, Ordering::Relaxed);
    Some(key)
}

/// How many keys [`answer`] gives (0 before the windows are told).
pub(crate) fn copies() -> usize {
    TILES.get().map_or(0, |t| copies_of(t.size))
}

/// The copy of key `key`: its window buffer, the title address of its first
/// byte, the offset of that byte in the buffer, its bytes. The buffers are
/// made by the time a chunk answers.
pub(crate) fn copy_of(key: usize) -> Option<(ID3D12Resource, u64, u64, u64)> {
    let t = TILES.get()?;
    let (form, w, off, o, len) = copy_span(key, t.size)?;
    let buffer = CARD.get()?.as_ref()?.buffers.get(w)?;
    let base = if form == 0 { t.cpu } else { t.gpu };
    Some((buffer.resource().clone(), (base + o) as u64, off as u64, len as u64))
}

/// The title finished writing a vertex copy's `len` bytes at `system`
/// (window A; `apps/darner`'s pager detour, as `crate::pieces::filled`):
/// with `DARNER_STREAM_WINDOWS=1` the accepted chunks on them take the new
/// bytes at the next send, as a piece's do (a write seen waits one send
/// more).
pub fn filled(system: usize, len: usize) {
    if !binding() || len == 0 {
        return;
    }
    let Some(t) = TILES.get() else { return };
    let to = system.saturating_add(len);
    if t.offset_in(system).is_none_or(|(_, form)| form != 0) || !(system..to).step_by(TILE).chain([to - 1]).any(|x| t.on_live(x)) {
        return;
    }
    let found = with_book(|b| {
        let mut found = Vec::new();
        for s in b.over(system, to) {
            let Some(e) = b.chunks.get_mut(&s).filter(|e| e.refused.is_none() && e.span.is_some()) else { continue };
            e.writes = e.writes.wrapping_add(1);
            found.push((s, e.serial, system.max(s), to.min(e.end)));
        }
        found
    });
    let Some(found) = found.filter(|f| !f.is_empty()) else { return };
    let staged: Vec<_> = found.into_iter().filter_map(|(s, serial, a, b)| Some((s, serial, a, b, stage(a, b - a)?))).collect();
    with_book(|b| {
        for (s, serial, a, e, staged) in staged {
            if b.accepted(s, serial).is_some() {
                b.pending.push(Pending { start: s, serial, from: a, len: e - a, staged: Some(staged), sends: 0, first: false });
            }
        }
    });
}

/// Buffer lookups since the last line: answered by a piece, by a loose
/// window, of those on a tile of a live placed chunk, by a stream window.
static LOOKUPS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// A buffer lookup was answered by a piece (`crate::shadow`).
#[inline]
pub(crate) fn piece_answer() {
    if on() {
        LOOKUPS[0].fetch_add(1, Ordering::Relaxed);
    }
}

/// A buffer lookup at `address` was answered by a loose window
/// (`crate::shadow`).
#[inline]
pub(crate) fn loose_answer(address: u64) {
    if on() {
        LOOKUPS[1].fetch_add(1, Ordering::Relaxed);
        if TILES.get().is_some_and(|t| t.on_live(address as usize)) {
            LOOKUPS[2].fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// The line, once every 5 s. Called from the host's tick.
pub(crate) fn tick() {
    static LAST: Mutex<Option<(u64, std::time::Instant)>> = Mutex::new(None);
    if !on() {
        return;
    }
    let mode = mode();
    let frame = crate::frame::current();
    let now = std::time::Instant::now();
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let (since, at) = last.get_or_insert((frame, now));
    let secs = now.duration_since(*at).as_secs_f64();
    if secs < 5.0 {
        return;
    }
    let frames = frame.saturating_sub(*since).max(1) as f64;
    *since = frame;
    *at = now;
    drop(last);
    let lookups: [u64; 4] = std::array::from_fn(|i| LOOKUPS[i].swap(0, Ordering::Relaxed));
    let bind = if binding() {
        let objects: [u64; 10] = std::array::from_fn(|i| OBJECTS[i].swap(0, Ordering::Relaxed));
        let why: Vec<String> =
            PIECE_REASONS.iter().zip(objects).filter(|&(_, n)| n != 0).map(|(name, n)| format!("{name} {n}")).collect();
        let (pieces, piece_bytes, own) = crate::pieces::memory();
        let large = crate::sparse::held(crate::sparse::Class::Geometry).0;
        let (held, _) = crate::sparse::held(crate::sparse::Class::Stream);
        let answering = TILES.get().map_or(0, |t| t.answers.read().unwrap_or_else(|e| e.into_inner()).len());
        format!(
            "; read by the card: buffer objects made in the window: answered by the window {}, by a piece {} ({}); \
             chunks answering now {answering}; buffer lookups per frame answered by a window {:.1}; card memory now: \
             placed pieces {pieces} ({:.1} MB of pieces; {:.1} MB in large buffers, {:.1} MB in own buffers) against \
             window tiles {:.1} MB",
            objects[BY_WINDOW],
            objects[..BY_WINDOW].iter().sum::<u64>(),
            if why.is_empty() { "none".to_string() } else { why.join(", ") },
            lookups[3] as f64 / frames,
            piece_bytes as f64 / 1e6,
            large as f64 / 1e6,
            own as f64 / 1e6,
            held as f64 / 1e6,
        )
    } else {
        String::new()
    };
    let mb = |n: u64| n as f64 / 1e6;
    let mut book = BOOK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(b) = book.as_mut() else {
        drop(book);
        tracing::info!(
            "stream windows (DARNER_STREAM_WINDOWS={mode}): no placement told yet; buffer lookups per frame: piece {:.1}, \
             loose window {:.1}",
            lookups[0] as f64 / frames,
            lookups[1] as f64 / frames,
        );
        return;
    };
    // The frame in progress counts for the most.
    let max: [u64; KINDS] = std::array::from_fn(|i| b.max[i].max(b.now[i]));
    let sum = b.sum;
    let refused: Vec<String> =
        REASONS.iter().zip(b.refused).map(|(name, (n, bytes))| format!("{name} {n} ({:.1} MB)", mb(bytes))).collect();
    let fill = if filling() {
        let counts: [u64; 6] = std::array::from_fn(|i| if i == MISMATCHES { 0 } else { COUNTS[i].swap(0, Ordering::Relaxed) });
        let mismatches = COUNTS[MISMATCHES].swap(0, Ordering::Relaxed);
        let (held, mapped) = crate::sparse::held(crate::sparse::Class::Stream);
        let with_memory = held / TILE as u64;
        format!(
            "; fill: tiles mapped on the card {mapped} ({:.1} MB), with memory {with_memory}, waiting to be unmapped {}; \
             per frame (mean/max): tiles mapped or unmapped on the queue {:.2}/{}, fills {:.2}/{}; filled {:.1} MB/s; \
             upload memory {:.1} MB; refused by the cap {}; fills dropped: unreadable {}, no upload memory {}; checks {} / \
             mismatches {} (passed over {}; mismatches since the start {})",
            mb(mapped * TILE as u64),
            with_memory.saturating_sub(b.mapped_tiles),
            sum[QUEUE_MAPS] as f64 / frames,
            max[QUEUE_MAPS],
            sum[FILLS] as f64 / frames,
            max[FILLS],
            mb(counts[FILLED_BYTES]) / secs,
            mb(UPLOAD_BYTES.load(Ordering::Relaxed)),
            b.capped,
            counts[UNREADABLE],
            counts[NO_UPLOAD],
            counts[CHECKED],
            mismatches,
            counts[PASSED_OVER],
            SAID_MISMATCHES.load(Ordering::Relaxed),
        )
    } else {
        String::new()
    };
    let line = format!(
        "stream windows (DARNER_STREAM_WINDOWS={mode}): live placed chunks {} ({:.1} MB); tiles covered {} ({} shared by \
         more than one chunk); tiles mapped {} ({:.1} MB of card memory); refused live chunks: {}; per frame (mean/max): \
         chunks placed {:.2}/{}, chunks released {:.2}/{}, tile mapping changes {:.2}/{}; replaced by a placement {:.2}; \
         fill {:.1} MB/s; writes ending a final chunk {:.2}; buffer lookups: piece {:.1}, loose \
         window {:.1} ({:.1} on tiles of live placed chunks){fill}{bind}",
        b.live.0,
        mb(b.live.1),
        b.covered,
        b.shared,
        b.mapped_tiles,
        mb(b.mapped_tiles * TILE as u64),
        refused.join(", "),
        sum[PLACED] as f64 / frames,
        max[PLACED],
        sum[RELEASED] as f64 / frames,
        max[RELEASED],
        sum[MAP_CHANGES] as f64 / frames,
        max[MAP_CHANGES],
        b.replaced as f64 / frames,
        mb(b.placed_bytes) / secs,
        b.writes as f64 / frames,
        lookups[0] as f64 / frames,
        lookups[1] as f64 / frames,
        lookups[2] as f64 / frames,
    );
    b.max = [0; KINDS];
    b.sum = [0; KINDS];
    b.now = [0; KINDS];
    b.placed_bytes = 0;
    b.replaced = 0;
    b.writes = 0;
    b.capped = 0;
    drop(book);
    tracing::info!("{line}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiles_shared_and_released() {
        let a = 0x10_0000_0000;
        let tiles: &'static Tiles = Box::leak(Box::new(Tiles::new(a, a + (1 << 30), 1 << 30)));
        let mut b = Book::new(tiles, None);
        // Tile 0 holds both, tile 1 the second only.
        b.place(a + 0x1000, 0x8000, 1);
        b.place(a + 0x9000, 0x8000, 1);
        assert_eq!((b.live.0, b.covered, b.shared, b.mapped_tiles), (2, 2, 1, 2));
        assert!(tiles.on_live(a + (1 << 30) + 0x10000));
        b.release(a + 0x1000, 0x8000, 2);
        assert_eq!((b.live.0, b.covered, b.shared, b.mapped_tiles), (1, 2, 0, 2));
        b.release(a + 0x9000, 0x8000, 2);
        assert_eq!((b.live.0, b.covered, b.shared, b.mapped_tiles), (0, 0, 0, 0));
        assert!(!tiles.on_live(a));
        assert_eq!(b.sum, [2, 2, 4, 0, 0]);
    }

    #[test]
    fn window_and_offset_of_an_address() {
        assert_eq!(window_of(0), (0, 0));
        assert_eq!(window_of(LINE - 1), (0, LINE - 1));
        assert_eq!(window_of(LINE), (1, 0));
        assert_eq!(window_of(5 * LINE + 0x12_3400), (5, 0x12_3400));
        assert!(!crosses(LINE - 0x1000, 0x1000));
        assert!(crosses(LINE - 0x1000, 0x1001));
        assert!(!crosses(LINE, 0x1000));
        assert!(!crosses(0, 0));
    }

    #[test]
    fn crossing_a_line_is_refused_and_the_cap_holds() {
        let a = 0x20_0000_0000;
        let tiles: &'static Tiles = Box::leak(Box::new(Tiles::new(a, a + (8 << 30), 8 << 30)));
        // A cap of three tiles.
        let mut b = Book::new(tiles, Some(3));
        assert_eq!(b.place(a + LINE - 0x1000, 0x2000, 1), None);
        assert_eq!(b.refused[Refused::Crossing as usize], (1, 0x2000));
        // Two tiles, then a third, then one past the cap.
        assert!(b.place(a + 0x10000, 0x20000, 1).is_some());
        assert!(b.place(a + 0x30000, 0x1000, 1).is_some());
        assert_eq!(b.mapped_tiles, 3);
        assert_eq!(b.place(a + 0x40000, 0x1000, 1), None);
        assert_eq!((b.refused[Refused::Cap as usize].0, b.capped), (1, 1));
        // A release makes room.
        b.release(a + 0x10000, 0x20000, 2);
        assert!(b.place(a + 0x50000, 0x1000, 2).is_some());
        // Counting only: no cap.
        let mut c = Book::new(tiles, None);
        assert!((0..8).all(|i| c.place(a + LINE + i * 0x10000, 0x1000, 1).is_some()));
    }

    #[test]
    fn a_write_keeps_a_filled_chunk_and_fills_it_again() {
        let a = 0x30_0000_0000;
        let tiles: &'static Tiles = Box::leak(Box::new(Tiles::new(a, a + (1 << 30), 1 << 30)));
        let mut b = Book::new(tiles, Some(1 << 10));
        let serial = b.place(a, 0x10000, 1).unwrap();
        b.written(a + 0x100, a + 0x200, false, 1);
        b.written(a + 0x800, a + 0x900, false, 1);
        assert!(b.accepted(a, serial).is_some_and(|e| e.writes == 2));
        assert_eq!(b.pending.len(), 1);
        assert_eq!((b.pending[0].from, b.pending[0].len), (a + 0x100, 0x800));
        // Counting: the write ends it.
        let mut c = Book::new(tiles, None);
        let serial = c.place(a, 0x10000, 1).unwrap();
        c.written(a + 0x100, a + 0x200, false, 1);
        assert!(c.accepted(a, serial).is_none());
        assert_eq!((c.mapped_tiles, c.refused[Refused::NotFinal as usize].0), (0, 1));
    }

    #[test]
    fn an_object_binds_only_wholly_inside_one_sent_chunk() {
        let a = 0x40_0000_0000;
        let tiles: &'static Tiles = Box::leak(Box::new(Tiles::new(a, a + (1 << 34), 1 << 34)));
        let mut b = Book::new(tiles, Some(1 << 20));
        b.answering = true;
        let serial = b.place(a + 0x10000, 0x20000, 1).unwrap();
        // Before its first fill was sent: a piece.
        assert_eq!(b.object(a + 0x10000, a + 0x11000), Err(NOT_SENT));
        b.first_sent(a + 0x10000, serial);
        assert_eq!(b.object(a + 0x10000, a + 0x30000), Ok(()));
        assert_eq!(b.object(a + 0x2f000, a + 0x2f000), Ok(()));
        // Past its end, before its start, or where no chunk is.
        assert_eq!(b.object(a + 0x2f000, a + 0x30001), Err(NOT_INSIDE));
        assert_eq!(b.object(a + 0xf000, a + 0x11000), Err(NOT_INSIDE));
        assert_eq!(b.object(a + 0x40000, a + 0x41000), Err(NOT_INSIDE));
        // A refused chunk says why; one over `SEG` never answers.
        assert!(b.place(a + 0x50000, 0x400, 1).is_none());
        assert_eq!(b.object(a + 0x50000, a + 0x50100), Err(Refused::Tiny as usize));
        let long = b.place(a + LINE, SEG + TILE, 1).unwrap();
        b.first_sent(a + LINE, long);
        assert_eq!(b.object(a + LINE, a + LINE + 0x100), Err(TOO_LONG));
        // A placement over it, then a release: no more.
        let again = b.place(a + 0x10000, 0x20000, 2).unwrap();
        assert_eq!(b.object(a + 0x10000, a + 0x11000), Err(NOT_SENT));
        b.first_sent(a + 0x10000, serial);
        assert_eq!(b.object(a + 0x10000, a + 0x11000), Err(NOT_SENT), "an older placement's fill counts for nothing");
        b.first_sent(a + 0x10000, again);
        b.release(a + 0x10000, 0x20000, 3);
        assert_eq!(b.object(a + 0x10000, a + 0x11000), Err(NOT_INSIDE));
    }

    #[test]
    fn copies_have_their_window_buffer_and_offset() {
        let size = (8 << 30) + (64 << 20);
        assert_eq!(copies_of(size), 130);
        assert_eq!(copy_span(0, size), Some((0, 0, 0, 0, 2 * SEG)));
        // The last copy of a buffer is cut at its end; the next begins the next buffer.
        assert_eq!(copy_span(31, size), Some((0, 0, 31 * SEG, 31 * SEG, SEG)));
        assert_eq!(copy_span(32, size), Some((0, 1, 0, LINE, 2 * SEG)));
        assert_eq!(copy_span(64, size), Some((0, 2, 0, 2 * LINE, 64 << 20)));
        // Window B's copies follow A's.
        assert_eq!(copy_span(65, size), Some((1, 0, 0, 0, 2 * SEG)));
        assert_eq!(copy_span(98, size), Some((1, 1, SEG, LINE + SEG, 2 * SEG)));
        assert_eq!(copy_span(130, size), None);
    }

    #[test]
    fn lookups_are_answered_from_the_first_fill_sent_to_the_release() {
        let (a, size) = (0x50_0000_0000usize, (8usize << 30) + (64 << 20));
        let gpu = a + (16 << 30);
        let tiles: &'static Tiles = Box::leak(Box::new(Tiles::new(a, gpu, size)));
        let mut b = Book::new(tiles, Some(1 << 20));
        b.answering = true;
        let at = LINE + 3 * SEG - 0x10000;
        let serial = b.place(a + at, 0x30000, 1).unwrap();
        assert_eq!(tiles.answers_at(gpu + at, 16), None, "not before the fill was sent");
        b.first_sent(a + at, serial);
        // Either window; the copy of the address's own 128 MiB, which holds the chunk to its end.
        let segs = size.div_ceil(SEG);
        assert_eq!(tiles.answers_at(a + at, 16), Some(at / SEG));
        assert_eq!(tiles.answers_at(gpu + at + 0x20000, 0), Some(segs + at / SEG + 1));
        let (form, w, off, o, len) = copy_span(segs + at / SEG + 1, size).unwrap();
        assert_eq!((form, w, off), (1, 1, 3 * SEG));
        assert!(o <= at + 0x20000 && at + 0x30000 <= o + len);
        assert_eq!(tiles.answers_at(gpu + at + 0x2ff00, 0x100), Some(segs + at / SEG + 1));
        assert_eq!(tiles.answers_at(gpu + at + 0x2ff00, 0x101), None, "past the chunk");
        assert_eq!(tiles.answers_at(gpu + at - 1, 1), None);
        // A write keeps it answering (its range is filled again).
        b.written(a + at + 0x100, a + at + 0x200, false, 2);
        assert!(tiles.answers_at(gpu + at, 16).is_some());
        assert_eq!(b.pending.len(), 1);
        // The release takes it away, and its tiles' counts with it.
        b.release(a + at, 0x30000, 3);
        assert_eq!(tiles.answers_at(gpu + at, 16), None);
        assert!(tiles.answering.iter().all(|n| n.load(Ordering::Relaxed) == 0));
        assert!(tiles.answers.read().unwrap().is_empty());
        // Not answering (fill only): never.
        let mut c = Book::new(tiles, Some(1 << 20));
        let serial = c.place(a + at, 0x30000, 1).unwrap();
        c.first_sent(a + at, serial);
        assert_eq!(tiles.answers_at(a + at, 16), None);
    }
}
