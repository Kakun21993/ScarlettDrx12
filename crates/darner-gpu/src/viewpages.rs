//! `DARNER_REF_STATS=1` (off by default): which pages of 1,024 slots of the
//! title's view heap the bound tables, the indices shaders pick within them
//! and the pass over textures picked by index touch, a frame and since the
//! start ([`line`]).
//!
//! For the design of a host heap that mirrors only what the title uses: the
//! title's heap has 1,245,184 slots (19 chunks of 65,536), a host view heap on
//! NVIDIA at most 1,000,000, so Darner mirrors the first 606,783 in place and
//! makes the tables past them anew every frame (about 40 % of the list
//! threads' time). The chunk counts (`draw.rs` `REF_CHUNKS`) give chunk 5
//! about 9,400 table groups a frame and chunks 6-18 about 830 each, but not
//! how much of a chunk is used, nor whether chunks 6-18 are rings (the used
//! part moves through the chunk over the frames: distinct pages in the last
//! 64 frames many times those of one frame) or areas that start again at the
//! chunk's start every frame (about the same).
//!
//! The 1,216 pages are 19 words of 64 bits, one word a chunk. Each of the last
//! [`RING`] frames (frames the title had presented when a list was
//! translated) has a bitmap per kind that list threads `fetch_or` into, only
//! where a bit is not set yet; a frame's bitmap is folded into the totals
//! when its place is taken again, 64 frames later, so lists translated late
//! for a frame still count.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// Slots of a page.
const PAGE: u32 = 1024;
/// The title's stock view heap; the bitmaps are sized for it.
pub(crate) const SLOTS: u32 = 1_245_184;
/// The title's view heap as made: only a heap at least this large is
/// counted. Smaller with `DARNER_TRANSIENT_PAGES` (`apps/darner`'s
/// `heap_budget` tells it before the title runs).
static TITLE_SLOTS: AtomicU32 = AtomicU32::new(SLOTS);

/// The title's view heap has `slots` slots (at most [`SLOTS`]).
pub fn set_title_slots(slots: u32) {
    TITLE_SLOTS.store(slots.min(SLOTS), Ordering::Relaxed);
}

pub(crate) fn title_slots() -> u32 {
    TITLE_SLOTS.load(Ordering::Relaxed)
}
/// Words of 64 pages: one a 64K-slot chunk.
const WORDS: usize = 19;
const PAGES: usize = WORDS * 64;
/// Frames kept apart, for the distinct pages of the last frames.
const RING: usize = 64;

/// Kinds: the slots of bound tables (from the table's base through the last
/// entry the shader declares or picks), the slots picked by index within a
/// table, the slots the pass over textures picked by index took.
pub(crate) const TABLES: usize = 0;
pub(crate) const PICKS: usize = 1;
pub(crate) const PASS: usize = 2;
const KINDS: usize = 3;

struct Frame {
    /// The frame whose bits these are; `u64::MAX` none yet.
    tag: AtomicU64,
    maps: [[AtomicU64; WORDS]; KINDS],
}

static FRAMES: [Frame; RING] = [const {
    Frame { tag: AtomicU64::new(u64::MAX), maps: [const { [const { AtomicU64::new(0) }; WORDS] }; KINDS] }
}; RING];

/// Frames folded, per kind and chunk: since the start, and since the last line.
struct Folded {
    frames: u64,
    since: [[u64; WORDS]; KINDS],
    /// Frames each page was touched in (saturating).
    counts: [[u16; PAGES]; KINDS],
    window: u64,
    /// Since the last line: pages touched, frames with any touched, and the
    /// sums of the lowest and highest page touched in the chunk.
    pages: [[u64; WORDS]; KINDS],
    seen: [[u64; WORDS]; KINDS],
    lo: [[u64; WORDS]; KINDS],
    hi: [[u64; WORDS]; KINDS],
}

static FOLDED: Mutex<Folded> = Mutex::new(Folded {
    frames: 0,
    since: [[0; WORDS]; KINDS],
    counts: [[0; PAGES]; KINDS],
    window: 0,
    pages: [[0; WORDS]; KINDS],
    seen: [[0; WORDS]; KINDS],
    lo: [[0; WORDS]; KINDS],
    hi: [[0; WORDS]; KINDS],
});

/// Calls `f(word, mask)` for the pages slots `first` through `first + n - 1`
/// lie in (`n` at least 1); pages past the heap's are left out.
fn each_word(first: u32, n: u32, mut f: impl FnMut(usize, u64)) {
    let lo = (first / PAGE) as usize;
    if lo >= PAGES {
        return;
    }
    let hi = ((first.saturating_add(n.max(1) - 1) / PAGE) as usize).min(PAGES - 1);
    for word in lo / 64..=hi / 64 {
        let a = lo.max(word * 64) - word * 64;
        let b = hi.min(word * 64 + 63) - word * 64;
        f(word, (u64::MAX >> (63 - b)) & (u64::MAX << a));
    }
}

/// Slots of `n` from `first` of kind `kind` were touched in frame `frame`.
pub(crate) fn note(kind: usize, frame: u64, first: u32, n: u32) {
    let at = &FRAMES[(frame % RING as u64) as usize];
    if at.tag.load(Ordering::Acquire) != frame && !take(at, frame) {
        return;
    }
    each_word(first, n, |word, mask| {
        let w = &at.maps[kind][word];
        if w.load(Ordering::Relaxed) & mask != mask {
            w.fetch_or(mask, Ordering::Relaxed);
        }
    });
}

/// Takes `at` for `frame`, folding the frame it held; false if it holds a
/// later frame (a thread 64 frames behind).
#[cold]
fn take(at: &Frame, frame: u64) -> bool {
    let mut f = FOLDED.lock().unwrap_or_else(|e| e.into_inner());
    let held = at.tag.load(Ordering::Acquire);
    if held == frame {
        return true;
    }
    if held != u64::MAX && held > frame {
        return false;
    }
    let maps: [[u64; WORDS]; KINDS] = std::array::from_fn(|k| std::array::from_fn(|w| at.maps[k][w].swap(0, Ordering::Relaxed)));
    if held != u64::MAX {
        fold(&mut f, &maps);
    }
    at.tag.store(frame, Ordering::Release);
    true
}

fn fold(f: &mut Folded, maps: &[[u64; WORDS]; KINDS]) {
    f.frames += 1;
    f.window += 1;
    for (kind, map) in maps.iter().enumerate() {
        for (word, &m) in map.iter().enumerate() {
            if m == 0 {
                continue;
            }
            f.since[kind][word] |= m;
            f.pages[kind][word] += u64::from(m.count_ones());
            f.seen[kind][word] += 1;
            f.lo[kind][word] += u64::from(m.trailing_zeros());
            f.hi[kind][word] += u64::from(63 - m.leading_zeros());
            let mut bits = m;
            while bits != 0 {
                let page = word * 64 + bits.trailing_zeros() as usize;
                f.counts[kind][page] = f.counts[kind][page].saturating_add(1);
                bits &= bits - 1;
            }
        }
    }
}

/// Slots a host heap mirroring `map` would need at a grain of `pages` pages
/// (1, 4 or 16: groups within a word).
fn grain_slots(map: &[u64; WORDS], pages: u32) -> u64 {
    let group = if pages >= 64 { u64::MAX } else { (1u64 << pages) - 1 };
    let groups: u64 = map
        .iter()
        .map(|&w| (0..64 / pages.min(64)).filter(|g| (w >> (g * pages.min(64))) & group != 0).count() as u64)
        .sum();
    groups * u64::from(pages) * u64::from(PAGE)
}

/// The lines (every five seconds, from `draw.rs` `ref_line`).
pub(crate) fn line() {
    let (frames, since, steady, window, pages, seen, lo, hi) = {
        let mut f = FOLDED.lock().unwrap_or_else(|e| e.into_inner());
        let half = f.frames.div_ceil(2).max(1);
        let steady = (0..PAGES).filter(|&p| f.counts.iter().any(|c| u64::from(c[p]) >= half)).count();
        (
            f.frames,
            f.since,
            steady,
            std::mem::take(&mut f.window),
            std::mem::take(&mut f.pages),
            std::mem::take(&mut f.seen),
            std::mem::take(&mut f.lo),
            std::mem::take(&mut f.hi),
        )
    };
    // The pages of the last 64 frames that had any.
    let newest = FRAMES.iter().map(|f| f.tag.load(Ordering::Acquire)).filter(|&t| t != u64::MAX).max();
    let mut last: [[u64; WORDS]; KINDS] = [[0; WORDS]; KINDS];
    if let Some(newest) = newest {
        for f in FRAMES.iter().filter(|f| f.tag.load(Ordering::Acquire).wrapping_add(RING as u64) > newest) {
            for (kind, map) in f.maps.iter().enumerate() {
                for (word, w) in map.iter().enumerate() {
                    last[kind][word] |= w.load(Ordering::Relaxed);
                }
            }
        }
    }
    let per = window.max(1) as f64;
    let names = ["bound tables", "indices picked in tables", "the pass over textures picked by index"];
    for kind in 0..KINDS {
        if kind != TABLES && since[kind].iter().all(|&w| w == 0) {
            continue;
        }
        let c: Vec<String> = (0..WORDS)
            .map(|w| {
                let range = match seen[kind][w] {
                    0 => "-".to_string(),
                    s => format!("{:.0}-{:.0}", lo[kind][w] as f64 / s as f64, hi[kind][w] as f64 / s as f64),
                };
                format!(
                    "{w}:{:.0}/{}/{range}/{}",
                    pages[kind][w] as f64 / per,
                    since[kind][w].count_ones(),
                    last[kind][w].count_ones()
                )
            })
            .collect();
        tracing::info!(
            "view heap pages of 1,024 slots {} touched, by 64K-slot chunk (DARNER_REF_STATS; chunk:a frame/since the start/lowest-highest page of the chunk a frame/in the last 64 frames): {}",
            names[kind],
            c.join(" ")
        );
    }
    let all: [u64; WORDS] = std::array::from_fn(|w| since.iter().fold(0, |a, k| a | k[w]));
    let distinct: u32 = all.iter().map(|w| w.count_ones()).sum();
    tracing::info!(
        "view heap pages tables, picks or the pass touched since the start (DARNER_REF_STATS): {distinct} of {PAGES} pages; slots a host heap would need: {} at 1,024-slot pages, {} at 4,096, {} at 16,384 (of {}); pages touched in at least half of {frames} frames: {steady}",
        grain_slots(&all, 1),
        grain_slots(&all, 4),
        grain_slots(&all, 16),
        title_slots()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marked(first: u32, n: u32) -> [u64; WORDS] {
        let mut map = [0u64; WORDS];
        each_word(first, n, |w, mask| map[w] |= mask);
        map
    }

    #[test]
    fn tables_mark_the_pages_they_span() {
        // Within one page.
        let m = marked(5 * 65_536 + 10, 8);
        assert_eq!(m[5], 1);
        assert_eq!(m.iter().filter(|&&w| w != 0).count(), 1);
        // Across a page: pages 1 and 2 of chunk 0.
        let m = marked(2 * 1024 - 1, 2);
        assert_eq!(m[0], 0b110);
        // n = 1 at the last slot of a page.
        assert_eq!(marked(1023, 1)[0], 1);
        // Across a chunk: the last page of chunk 5, the first two of chunk 6.
        let m = marked(6 * 65_536 - 1, 1 + 1024 + 1);
        assert_eq!(m[5], 1 << 63);
        assert_eq!(m[6], 0b11);
        // A whole chunk and the first page of the next.
        let m = marked(65_536, 65_537);
        assert_eq!(m[1], u64::MAX);
        assert_eq!(m[2], 1);
        // Past the heap: left out; up to its end: clamped.
        assert_eq!(marked(SLOTS, 4), [0; WORDS]);
        let m = marked(SLOTS - 1, 4096);
        assert_eq!(m[18], 1 << 63);
        // n = 0 counts as one slot.
        assert_eq!(marked(3 * 1024, 0)[0], 1 << 3);
    }

    #[test]
    fn grain_counts_groups_of_pages() {
        let mut map = [0u64; WORDS];
        // Pages 0, 1, 5 and 63 of chunk 0, page 0 of chunk 18.
        map[0] = 0b10_0011 | (1 << 63);
        map[18] = 1;
        assert_eq!(grain_slots(&map, 1), 5 * 1024);
        // 4-page groups: 0 (0, 1), 1 (5), 15 (63), and chunk 18's first.
        assert_eq!(grain_slots(&map, 4), 4 * 4096);
        // 16-page groups: 0 (0, 1, 5), 3 (63), chunk 18's first.
        assert_eq!(grain_slots(&map, 16), 3 * 16_384);
    }

    #[test]
    fn folds_low_high_and_counts() {
        let mut f = Folded {
            frames: 0,
            since: [[0; WORDS]; KINDS],
            counts: [[0; PAGES]; KINDS],
            window: 0,
            pages: [[0; WORDS]; KINDS],
            seen: [[0; WORDS]; KINDS],
            lo: [[0; WORDS]; KINDS],
            hi: [[0; WORDS]; KINDS],
        };
        let mut maps = [[0u64; WORDS]; KINDS];
        maps[TABLES][6] = (1 << 2) | (1 << 40);
        fold(&mut f, &maps);
        maps[TABLES][6] = 1 << 3;
        fold(&mut f, &maps);
        assert_eq!(f.frames, 2);
        assert_eq!(f.pages[TABLES][6], 3);
        assert_eq!(f.seen[TABLES][6], 2);
        assert_eq!((f.lo[TABLES][6], f.hi[TABLES][6]), (2 + 3, 40 + 3));
        assert_eq!(f.since[TABLES][6].count_ones(), 3);
        assert_eq!(f.counts[TABLES][6 * 64 + 2], 1);
        assert_eq!(f.counts[TABLES][6 * 64 + 40], 1);
        assert_eq!(f.counts[PICKS][6 * 64 + 2], 0);
    }
}
