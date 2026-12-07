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

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

/// `DARNER_STREAM_WINDOWS=count`: count and log. Read once.
#[inline]
pub fn counting() -> bool {
    crate::valued!("DARNER_STREAM_WINDOWS", bool, |v| v == Some("count"))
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
    /// Not wholly in the window (or past the tiles counted).
    Other,
}

const REASONS: [&str; 5] = [
    "crossing a 4 GiB line",
    "under 0x801 bytes",
    "not final (written after placement)",
    "card-writable (shader writes put back)",
    "other (not wholly in the window)",
];

/// The windows and the live placed chunks on each tile, read without a lock
/// by [`loose_answer`] and [`write_seen`]; made once.
pub(crate) struct Tiles {
    cpu: usize,
    gpu: usize,
    size: usize,
    live: Box<[AtomicU32]>,
}

impl Tiles {
    pub(crate) fn new(cpu: usize, gpu: usize, size: usize) -> Self {
        let n = size.div_ceil(TILE).min(MAX_TILES);
        Self { cpu, gpu, size, live: (0..n).map(|_| AtomicU32::new(0)).collect() }
    }

    /// The offset in the window of `at`, in either window.
    fn offset(&self, at: usize) -> Option<usize> {
        if at >= self.cpu && at - self.cpu < self.size {
            Some(at - self.cpu)
        } else if at >= self.gpu && at - self.gpu < self.size {
            Some(at - self.gpu)
        } else {
            None
        }
    }

    /// Whether a live placed chunk lies on the tile of `at` (either window).
    fn on_live(&self, at: usize) -> bool {
        self.offset(at).and_then(|o| self.live.get(o / TILE)).is_some_and(|n| n.load(Ordering::Relaxed) != 0)
    }
}

/// A live placed chunk: its end (window A) and why it would get no window.
struct Entry {
    end: usize,
    refused: Option<Refused>,
}

/// Event kinds counted per frame.
const PLACED: usize = 0;
const RELEASED: usize = 1;
const MAP_CHANGES: usize = 2;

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
    refused: [(u64, u64); 5],
    /// The frame the counts of `now` are of; per event kind: this frame's
    /// count, the period's most in a frame and sum.
    frame: u64,
    now: [u64; 3],
    max: [u64; 3],
    sum: [u64; 3],
    /// Since the last line: bytes placed, chunks replaced by a placement over
    /// them, writes that ended a final chunk.
    placed_bytes: u64,
    replaced: u64,
    writes: u64,
}

impl Book {
    pub(crate) fn new(tiles: &'static Tiles) -> Self {
        Self {
            tiles,
            mapped: vec![0; tiles.live.len()].into_boxed_slice(),
            chunks: BTreeMap::new(),
            live: (0, 0),
            covered: 0,
            shared: 0,
            mapped_tiles: 0,
            refused: [(0, 0); 5],
            frame: 0,
            now: [0; 3],
            max: [0; 3],
            sum: [0; 3],
            placed_bytes: 0,
            replaced: 0,
            writes: 0,
        }
    }

    fn event(&mut self, kind: usize, n: u64, frame: u64) {
        if frame != self.frame {
            for i in 0..3 {
                self.max[i] = self.max[i].max(self.now[i]);
            }
            self.now = [0; 3];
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

    /// Why `[from, to)` would get no window when placed.
    fn refusal(&self, from: usize, to: usize) -> Option<Refused> {
        let o = from.wrapping_sub(self.tiles.cpu);
        if self.span(from, to).is_none() {
            Some(Refused::Other)
        } else if to - from < TINY {
            Some(Refused::Tiny)
        } else if o / LINE != (o + (to - from) - 1) / LINE {
            Some(Refused::Crossing)
        } else {
            None
        }
    }

    fn take_out(&mut self, start: usize, frame: u64) {
        let Some(e) = self.chunks.remove(&start) else { return };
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
    /// the live chunks it overlaps.
    pub(crate) fn place(&mut self, at: usize, size: usize, frame: u64) {
        let Some(end) = at.checked_add(size).filter(|_| at != 0 && size != 0) else { return };
        for s in self.over(at, end) {
            self.take_out(s, frame);
            self.replaced += 1;
        }
        let refused = self.refusal(at, end);
        self.chunks.insert(at, Entry { end, refused });
        self.live.0 += 1;
        self.live.1 += size as u64;
        self.placed_bytes += size as u64;
        self.live_tiles(at, end, true);
        if let Some(r) = refused {
            self.refused[r as usize].0 += 1;
            self.refused[r as usize].1 += size as u64;
        } else {
            let n = self.map_tiles(at, end, true);
            self.event(MAP_CHANGES, n, frame);
        }
        self.event(PLACED, 1, frame);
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
    /// final no more.
    fn written(&mut self, from: usize, to: usize, card: bool, frame: u64) {
        let why = if card { Refused::CardWritable } else { Refused::NotFinal };
        for s in self.over(from, to) {
            let Some(e) = self.chunks.get_mut(&s) else { continue };
            if e.refused.is_some() {
                continue;
            }
            e.refused = Some(why);
            let end = e.end;
            self.refused[why as usize].0 += 1;
            self.refused[why as usize].1 += (end - s) as u64;
            self.writes += 1;
            let n = self.map_tiles(s, end, false);
            self.event(MAP_CHANGES, n, frame);
        }
    }
}

static TILES: OnceLock<Tiles> = OnceLock::new();
static BOOK: Mutex<Option<Book>> = Mutex::new(None);

/// The book, made at the first use once the windows are told.
fn with_book(f: impl FnOnce(&mut Book)) {
    let mut book = BOOK.lock().unwrap_or_else(|e| e.into_inner());
    if book.is_none() {
        let Some(w) = crate::streamed::windows() else { return };
        *book = Some(Book::new(TILES.get_or_init(|| Tiles::new(w.cpu, w.gpu, w.size))));
    }
    if let Some(book) = book.as_mut() {
        f(book);
    }
}

/// The title placed a resource whose physical chunks are `chunks` (window
/// A, bytes). Called by the front end's detour after the title's function.
pub fn placed(chunks: &[(usize, usize)]) {
    if !counting() {
        return;
    }
    let frame = crate::frame::current();
    with_book(|b| {
        for &(at, size) in chunks {
            b.place(at, size, frame);
        }
    });
}

/// The physical chunk at `at` (window A), `size` bytes, goes back to the
/// pager. Called by the front end's detours before the title's function.
pub fn released(at: usize, size: usize) {
    if !counting() || at == 0 {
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
    if !counting() || len == 0 {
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

/// Buffer lookups since the last line: answered by a piece, by a loose
/// window, and of those on a tile of a live placed chunk.
static LOOKUPS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// A buffer lookup was answered by a piece (`crate::shadow`).
#[inline]
pub(crate) fn piece_answer() {
    if counting() {
        LOOKUPS[0].fetch_add(1, Ordering::Relaxed);
    }
}

/// A buffer lookup at `address` was answered by a loose window
/// (`crate::shadow`).
#[inline]
pub(crate) fn loose_answer(address: u64) {
    if counting() {
        LOOKUPS[1].fetch_add(1, Ordering::Relaxed);
        if TILES.get().is_some_and(|t| t.on_live(address as usize)) {
            LOOKUPS[2].fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// The line, once every 5 s. Called from the host's tick.
pub(crate) fn tick() {
    static LAST: Mutex<Option<(u64, std::time::Instant)>> = Mutex::new(None);
    if !counting() {
        return;
    }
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
    let lookups: [u64; 3] = std::array::from_fn(|i| LOOKUPS[i].swap(0, Ordering::Relaxed));
    let mb = |n: u64| n as f64 / 1e6;
    let mut book = BOOK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(b) = book.as_mut() else {
        drop(book);
        tracing::info!(
            "stream windows (DARNER_STREAM_WINDOWS=count): no placement told yet; buffer lookups per frame: piece {:.1}, \
             loose window {:.1}",
            lookups[0] as f64 / frames,
            lookups[1] as f64 / frames,
        );
        return;
    };
    // The frame in progress counts for the most.
    let max: [u64; 3] = std::array::from_fn(|i| b.max[i].max(b.now[i]));
    let sum = b.sum;
    let refused: Vec<String> =
        REASONS.iter().zip(b.refused).map(|(name, (n, bytes))| format!("{name} {n} ({:.1} MB)", mb(bytes))).collect();
    let line = format!(
        "stream windows (DARNER_STREAM_WINDOWS=count): live placed chunks {} ({:.1} MB); tiles covered {} ({} shared by \
         more than one chunk); tiles mapped {} ({:.1} MB of card memory); refused live chunks: {}; per frame (mean/max): \
         chunks placed {:.2}/{}, chunks released {:.2}/{}, tile mapping changes {:.2}/{}; replaced by a placement {:.2}; \
         fill {:.1} MB/s; writes ending a final chunk {:.2}; buffer lookups: piece {:.1}, loose window {:.1} ({:.1} on \
         tiles of live placed chunks)",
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
    b.max = [0; 3];
    b.sum = [0; 3];
    b.now = [0; 3];
    b.placed_bytes = 0;
    b.replaced = 0;
    b.writes = 0;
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
        let mut b = Book::new(tiles);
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
        assert_eq!(b.sum, [2, 2, 4]);
    }
}
