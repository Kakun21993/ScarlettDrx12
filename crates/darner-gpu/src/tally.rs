//! Counts kept by a thread of its own while it translates a list, added to the process-wide
//! counters once at the end ([`gather`]).
//!
//! Why: the threads that translate lists (`crate::list::thin`) counted every draw, table
//! and entry straight into counters all of them share, about 110,000 writes a frame on a
//! few cache lines from seven or eight threads at once. A thread now counts into its own
//! cells while it translates; anywhere else [`add`] adds to the counter at once, as before.
//! Every line of the log reads the counters once a frame, so its numbers stay the same
//! (a stream still being translated is counted when it is done).

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Counters one thread may hold at a time; past that, [`add`] adds at once.
const SLOTS: usize = 256;

struct Tally {
    /// The thread is in [`gather`].
    on: Cell<bool>,
    /// The counter of each cell, by address (0: none).
    at: [Cell<usize>; SLOTS],
    n: [Cell<u64>; SLOTS],
}

thread_local! {
    // (Const and without a destructor: nothing is registered for the thread's end.)
    static TALLY: Tally = const {
        Tally { on: Cell::new(false), at: [const { Cell::new(0) }; SLOTS], n: [const { Cell::new(0) }; SLOTS] }
    };
}

impl Tally {
    /// Adds `n` in the cell of the counter at `p`: false if every cell holds another.
    #[inline]
    fn put(&self, p: usize, n: u64) -> bool {
        let mut i = ((p >> 3).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 56) as usize % SLOTS;
        for _ in 0..SLOTS {
            let at = self.at[i].get();
            if at == p {
                self.n[i].set(self.n[i].get() + n);
                return true;
            }
            if at == 0 {
                self.at[i].set(p);
                self.n[i].set(n);
                return true;
            }
            i = (i + 1) % SLOTS;
        }
        false
    }

    fn flush(&self) {
        for (at, n) in self.at.iter().zip(&self.n) {
            let p = at.replace(0);
            if p != 0 {
                // SAFETY: put there by `add` from a `&'static AtomicU64`.
                unsafe { &*(p as *const AtomicU64) }.fetch_add(n.replace(0), Relaxed);
            }
        }
    }
}

/// Adds `n` to `counter`: in this thread's cell while it is in [`gather`], else at once.
#[inline]
pub(crate) fn add(counter: &'static AtomicU64, n: u64) {
    let p = std::ptr::from_ref(counter) as usize;
    if !TALLY.with(|t| t.on.get() && t.put(p, n)) {
        counter.fetch_add(n, Relaxed);
    }
}

/// While it lives, [`add`] on this thread counts into the thread's cells; they are added to
/// the counters when it goes (also when the thread unwinds). Nested, the outermost adds.
pub(crate) struct Gathering {
    outer: bool,
}

/// Whether this thread is in [`gather`] (translating a stream of a list).
#[inline]
pub(crate) fn gathering() -> bool {
    TALLY.with(|t| t.on.get())
}

pub(crate) fn gather() -> Gathering {
    Gathering { outer: TALLY.with(|t| !t.on.replace(true)) }
}

impl Drop for Gathering {
    fn drop(&mut self) {
        if self.outer {
            TALLY.with(|t| {
                t.flush();
                t.on.set(false);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static A: AtomicU64 = AtomicU64::new(0);
    static B: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

    #[test]
    fn tallies_of_two_threads_sum_in_the_counters_once_both_flush() {
        let count = |n: u64| {
            let g = gather();
            for _ in 0..n {
                add(&A, 1);
                add(&B[2], 2);
            }
            // Nested: still this thread's own.
            drop(gather());
            // Not added yet (no other test counts into these).
            let held = (A.load(Relaxed), B[2].load(Relaxed));
            drop(g);
            held
        };
        let first = std::thread::spawn(move || count(5)).join().unwrap();
        assert_eq!(first, (0, 0));
        assert_eq!((A.load(Relaxed), B[2].load(Relaxed)), (5, 10));
        let second = std::thread::spawn(move || count(7)).join().unwrap();
        assert_eq!(second, (5, 10));
        assert_eq!((A.load(Relaxed), B[2].load(Relaxed)), (12, 24));
        // Outside a gathering: at once.
        add(&B[0], 3);
        assert_eq!(B[0].load(Relaxed), 3);
        assert_eq!(B[1].load(Relaxed), 0);
    }

    #[test]
    fn more_counters_than_cells_are_added_at_once() {
        static MANY: [AtomicU64; SLOTS + 8] = [const { AtomicU64::new(0) }; SLOTS + 8];
        std::thread::spawn(|| {
            let _g = gather();
            for c in &MANY {
                add(c, 1);
            }
            // The cells hold SLOTS of them; the rest went at once.
            assert_eq!(MANY.iter().map(|c| c.load(Relaxed)).sum::<u64>(), 8);
        })
        .join()
        .unwrap();
        assert!(MANY.iter().all(|c| c.load(Relaxed) == 1));
    }
}
