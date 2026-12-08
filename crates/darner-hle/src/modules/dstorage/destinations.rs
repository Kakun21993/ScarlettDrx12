//! Where reads in flight will write: the address destinations of every read
//! from the moment the title enqueues it until its bytes have landed or it is
//! dropped (a queue closed, or the queue refused it). The stream arena
//! (`crate::pager`, `DARNER_STREAM_ARENA`) asks before it releases a block;
//! the answer it had before knew only the reads being written at that moment,
//! so a queued read into a released block went unguarded.
//!
//! From the port source's `dstorage/destinations.rs` (GPL-3.0-or-later, as
//! ours). The arena asks while
//! holding its own lock, so the answer must not walk thousands of queued
//! reads: ranges are kept in one ordered map per size class (the class is the
//! length's highest bit), keyed by `(start, end)` with a count for duplicates.
//! Adding and removing are one map operation each (O(log n)); a query looks
//! in each class that holds anything only at starts within one class-maximum
//! length below the query's end, and walks back from there. Physical-page
//! destinations are not indexed (the arena hands out addresses).
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

pub(super) struct Destinations {
    /// By size class (a destination's length is a u32, so 32 classes):
    /// `(start, end)` and how many reads have exactly that range.
    ranges: [BTreeMap<(usize, usize), usize>; 32],
    /// A bit per class holding anything.
    nonempty: u32,
    /// Ranges indexed now (duplicates counted), the most at once, and
    /// removals of a range not indexed (none should happen).
    pub(super) entries: u64,
    pub(super) most: u64,
    pub(super) stray: u64,
}

impl Default for Destinations {
    fn default() -> Self {
        Self::new()
    }
}

impl Destinations {
    /// An empty index; `const` so that it can live in a static.
    pub(super) const fn new() -> Destinations {
        Destinations { ranges: [const { BTreeMap::new() }; 32], nonempty: 0, entries: 0, most: 0, stray: 0 }
    }

    fn key(at: usize, len: u32) -> (usize, (usize, usize)) {
        let len = len.max(1);
        (len.ilog2() as usize, (at, at.saturating_add(len as usize)))
    }

    pub(super) fn add(&mut self, at: usize, len: u32) {
        let (class, key) = Self::key(at, len);
        *self.ranges[class].entry(key).or_default() += 1;
        self.nonempty |= 1 << class;
        self.entries += 1;
        self.most = self.most.max(self.entries);
    }

    pub(super) fn remove(&mut self, at: usize, len: u32) {
        let (class, key) = Self::key(at, len);
        let range = &mut self.ranges[class];
        match range.entry(key) {
            Entry::Occupied(mut e) => {
                *e.get_mut() -= 1;
                if *e.get() == 0 {
                    e.remove();
                }
                self.entries -= 1;
            }
            Entry::Vacant(_) => self.stray += 1,
        }
        if range.is_empty() {
            self.nonempty &= !(1 << class);
        }
    }

    /// Whether any indexed range meets `[at, at + len)`; ranges that only
    /// touch it do not.
    pub(super) fn writes_into(&self, at: usize, len: usize) -> bool {
        let end = at.saturating_add(len.max(1));
        let mut active = self.nonempty;
        while active != 0 {
            let class = active.trailing_zeros() as usize;
            active &= active - 1;
            // A range of this class is shorter than 2^(class + 1), so one
            // that reaches past `at` starts above `at - max_len`.
            let max_len = (1usize << (class + 1)) - 1;
            let first = at.saturating_sub(max_len - 1);
            if self.ranges[class].range((first, 0)..(end, 0)).rev().any(|(&(_, to), _)| at < to) {
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(live: &[(usize, u32)], at: usize, len: usize) -> bool {
        live.iter()
            .any(|&(a, n)| a < at.saturating_add(len.max(1)) && at < a.saturating_add(n.max(1) as usize))
    }

    #[test]
    fn touching_ranges_do_not_overlap_and_inner_ones_do() {
        let mut idx = Destinations::new();
        idx.add(0x10000, 0x1000);
        assert!(!idx.writes_into(0xf000, 0x1000), "ends where the read starts");
        assert!(!idx.writes_into(0x11000, 0x1000), "starts where the read ends");
        assert!(idx.writes_into(0xf000, 0x1001));
        assert!(idx.writes_into(0x10fff, 1));
        assert!(idx.writes_into(0x10800, 0x10));
        assert!(idx.writes_into(0, 0x100000), "a block holding the whole read");
        idx.remove(0x10000, 0x1000);
        assert!(!idx.writes_into(0, 0x100000));
        assert_eq!((idx.entries, idx.most, idx.stray, idx.nonempty), (0, 1, 0, 0));
    }

    #[test]
    fn a_block_is_free_only_after_its_last_overlapping_read_is_removed() {
        let mut idx = Destinations::new();
        // Several ranges of one request, a duplicate, and an empty one.
        let mut live = vec![(0x18000, 0x24000), (0x20000, 0x200), (0x20000, 0x200), (0x40000, 0)];
        for &(a, n) in &live {
            idx.add(a, n);
        }
        assert_eq!((idx.entries, idx.most), (4, 4));
        for _ in 0..=live.len() {
            for at in [0x17fff, 0x18000, 0x20000, 0x201ff, 0x20200, 0x3bfff, 0x3c000, 0x40000, 0x40001] {
                for len in [0, 1, 0x10000] {
                    assert_eq!(idx.writes_into(at, len), scan(&live, at, len), "{at:#x} {len:#x}");
                }
            }
            if !live.is_empty() {
                let (a, n) = live.remove(0);
                idx.remove(a, n);
            }
        }
        assert_eq!((idx.entries, idx.most, idx.stray, idx.nonempty), (0, 4, 0, 0));
        idx.add(usize::MAX - 5, u32::MAX);
        assert!(idx.writes_into(usize::MAX - 1, 0));
        assert!(!idx.writes_into(0, 1));
    }

    #[test]
    fn removing_a_range_never_added_is_harmless_and_counted() {
        let mut idx = Destinations::new();
        idx.add(0x1000, 0x100);
        idx.remove(0x1000, 0x200);
        idx.remove(0x9000, 0x100);
        assert_eq!((idx.entries, idx.stray), (1, 2));
        assert!(idx.writes_into(0x1000, 1));
        idx.remove(0x1000, 0x100);
        idx.remove(0x1000, 0x100);
        assert_eq!((idx.entries, idx.stray, idx.nonempty), (0, 3, 0));
    }

    #[test]
    fn queries_match_scanning_a_mixed_batch() {
        let mut rng = 0x1254_ed99u32;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            rng as usize
        };
        let mut idx = Destinations::new();
        let live: Vec<_> = (0..500).map(|_| (next() % (192 << 20), 4096u32 << (next() % 7))).collect();
        for &(a, n) in &live {
            idx.add(a, n);
        }
        for _ in 0..2048 {
            let (at, len) = ((next() % 8192) << 16, 65536 << (next() % 3));
            assert_eq!(idx.writes_into(at, len), scan(&live, at, len));
        }
    }

    /// The stream arena's queries replayed against a plain scan: `count`
    /// reads in flight, `probes` blocks asked about; with `timing`, both
    /// ways timed.
    fn replay(count: usize, probes: usize, timing: bool) {
        use std::hint::black_box;
        use std::time::Instant;
        let mut rng = 0x1254_ed99u32;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            rng as usize
        };
        let mut index = Destinations::default();
        let live: Vec<_> = (0..count).map(|_| (next() % (192 << 20), 4096u32 << (next() % 7))).collect();
        for &(a, n) in &live {
            index.add(a, n);
        }
        let queries: Vec<_> = (0..probes).map(|_| ((next() % 8192) << 16, 65536 << (next() % 3))).collect();
        let run = |indexed: bool| {
            let start = Instant::now();
            let results: Vec<_> = queries
                .iter()
                .map(|&(a, n)| if indexed { black_box(&index).writes_into(a, n) } else { scan(black_box(&live), a, n) })
                .collect();
            (results, start.elapsed())
        };
        let (baseline, _) = run(false);
        for indexed in if timing { &[false, true, true, false][..] } else { &[true][..] } {
            let (result, elapsed) = run(*indexed);
            assert_eq!(baseline, result);
            if timing {
                println!(
                    "requests={count} probes={probes} indexed={indexed} intersect={} ms={:.3}",
                    result.iter().filter(|&&v| v).count(),
                    elapsed.as_secs_f64() * 1000.0
                );
            }
        }
    }

    #[test]
    #[ignore = "single-thread CPU timing, no title or GPU"]
    fn compare_chase_sized_stream_batches() {
        for count in [64, 1024, 4095] {
            replay(count, 8192, true);
        }
    }
}
