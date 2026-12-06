//! What the threads that translate lists look up in tables all of them share, kept by each
//! thread for itself (`DARNER_LIST_UNSHARED=1`, off by default).
//!
//! Why: with each list thread on a performance core of its own, the on-processor time per
//! draw or dispatch grew by about a microsecond with every thread added (6.5 us with one,
//! 9.7 with four, 13.8 with eight), a steady climb with no step: memory every thread writes,
//! not where the threads run. Per table entry each thread took the read lock of the view
//! table (`crate::descriptor` `with_view_at`, a locked write on the lock's word), cloned and
//! dropped the buffer copy a buffer view reads (`crate::descriptor::host::buffer_copy`, two
//! locked writes on the copy's count), and each dynamic slot took a reference of its own on
//! what it shows. With the switch:
//!
//! 1. Object views (records of kind 0) are kept per thread by `(entry, generation)`
//!    ([`ViewCache`]), each with the count of the table's entry changes it was read at
//!    (`crate::descriptor::VIEW_ENTRIES_MOVED`, raised under the table's write lock before
//!    any entry's generation moves). A kept view is used only while the count is the same.
//! 2. The buffer copy of a buffer view is kept per thread for the stream being translated
//!    ([`SpanCache`]), with `crate::shadow::changes` as it was before it was looked up; it is
//!    used only while that count is the same and let go when the stream is translated.
//! 3. Dynamic slots hold no reference of their own: the list holds one per view, as
//!    `DARNER_SLOT_REFS_ONCE=1` does (`crate::descriptor::host::slot_refs_once`).
//!
//! Each part counts its use for the list line ([`line_part`]).

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// `DARNER_LIST_UNSHARED=1`, read once.
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_LIST_UNSHARED").is_some_and(|v| v == "1"))
}

/// Whether this thread keeps its own lookups now: the switch, and a stream of a list being
/// translated here (`crate::tally::gather`).
#[inline]
pub(crate) fn here() -> bool {
    on() && crate::tally::gathering()
}

/// Since the last line: views from the thread's own ([`ViewCache`]), views looked up in the
/// table, kept views found stale; buffer copies from the thread's own ([`SpanCache`]),
/// buffer copies looked up; dynamic slots shown with no reference of their own.
pub(crate) static COUNTS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
pub(crate) const VIEW_HIT: usize = 0;
pub(crate) const VIEW_LOOKED_UP: usize = 1;
pub(crate) const VIEW_STALE: usize = 2;
pub(crate) const COPY_HIT: usize = 3;
pub(crate) const COPY_LOOKED_UP: usize = 4;
pub(crate) const SLOT_UNHELD: usize = 5;

#[inline]
pub(crate) fn count(what: usize) {
    crate::tally::add(&COUNTS[what], 1);
}

/// The part of the list line (empty with the switch off).
pub(crate) fn line_part(frames: f64) -> String {
    if !on() {
        return String::new();
    }
    let c = COUNTS.each_ref().map(|a| a.swap(0, Relaxed) as f64 / frames.max(1.0));
    format!(
        "; shared tables kept per thread (DARNER_LIST_UNSHARED): views {:.0} from the thread's own, {:.0} looked up ({:.0} kept found stale), buffer copies {:.0} from the thread's own, {:.0} looked up, {:.0} dynamic slots held by their list",
        c[VIEW_HIT], c[VIEW_LOOKED_UP], c[VIEW_STALE], c[COPY_HIT], c[COPY_LOOKED_UP], c[SLOT_UNHELD]
    )
}

/// A direct-mapped store of `(entry, generation) -> view` with the change count each was
/// read at.
pub(crate) struct ViewCache<V> {
    slots: Vec<Option<(u32, u32, u64, V)>>,
}

impl<V: Clone> ViewCache<V> {
    pub(crate) const SLOTS: usize = 2048;

    pub(crate) const fn new() -> Self {
        Self { slots: Vec::new() }
    }

    fn at(i: u32, generation: u32) -> usize {
        let h = (u64::from(i) | u64::from(generation) << 32).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        (h >> 53) as usize % Self::SLOTS
    }

    /// The view kept for `(i, generation)` if it was read at the count `changes`; a kept one
    /// read at another count is let go (`Err`).
    pub(crate) fn get(&mut self, i: u32, generation: u32, changes: u64) -> Result<Option<V>, ()> {
        let Some(slot) = self.slots.get_mut(Self::at(i, generation)) else {
            return Ok(None);
        };
        match slot {
            Some((si, sg, at, view)) if (*si, *sg) == (i, generation) => {
                if *at == changes {
                    Ok(Some(view.clone()))
                } else {
                    *slot = None;
                    Err(())
                }
            }
            _ => Ok(None),
        }
    }

    /// Keeps `view` for `(i, generation)`, read at the count `changes` (taken before it was
    /// read), in place of what had that slot.
    pub(crate) fn put(&mut self, i: u32, generation: u32, changes: u64, view: V) {
        if self.slots.is_empty() {
            self.slots.resize_with(Self::SLOTS, || None);
        }
        self.slots[Self::at(i, generation)] = Some((i, generation, changes, view));
    }
}

/// A direct-mapped store of lookups by key, each with the change count it was made at, for
/// one stream's translation: emptied ([`SpanCache::clear`]) when it is done, so what it
/// holds lives no longer than that.
pub(crate) struct SpanCache<K, V> {
    slots: Vec<Option<(K, u64, V)>>,
}

impl<K: PartialEq + std::hash::Hash, V> SpanCache<K, V> {
    pub(crate) const SLOTS: usize = 256;

    pub(crate) const fn new() -> Self {
        Self { slots: Vec::new() }
    }

    fn at(key: &K) -> usize {
        let mut h = Fold(0);
        key.hash(&mut h);
        (h.0.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 56) as usize % Self::SLOTS
    }

    /// Takes out what is kept for `key` if it was made at `changes` (a kept one made at
    /// another count is let go); put it back with [`SpanCache::put`] after use.
    pub(crate) fn take(&mut self, key: &K, changes: u64) -> Option<V> {
        let slot = self.slots.get_mut(Self::at(key))?;
        match slot.take() {
            Some((k, at, v)) if k == *key && at == changes => Some(v),
            Some(other) if other.0 != *key => {
                *slot = Some(other);
                None
            }
            _ => None,
        }
    }

    pub(crate) fn put(&mut self, key: K, changes: u64, value: V) {
        if self.slots.is_empty() {
            self.slots.resize_with(Self::SLOTS, || None);
        }
        let at = Self::at(&key);
        self.slots[at] = Some((key, changes, value));
    }

    pub(crate) fn clear(&mut self) {
        self.slots.iter_mut().for_each(|s| *s = None);
    }
}

/// A small hasher for [`SpanCache`]'s slots (not for maps: no resistance to chosen keys).
struct Fold(u64);

impl std::hash::Hasher for Fold {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 = (self.0.rotate_left(5) ^ u64::from(*b)).wrapping_mul(0x5170_3e5d_8f2b_1a45);
        }
    }
    fn write_u32(&mut self, n: u32) {
        self.write_u64(u64::from(n));
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x5170_3e5d_8f2b_1a45);
    }
    fn write_usize(&mut self, n: usize) {
        self.write_u64(n as u64);
    }
}

/// The stream is translated: what this thread kept for it goes.
pub(crate) fn span_end() {
    #[cfg(windows)]
    crate::descriptor::host::copies_let_go();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn view_cache_hits_until_the_count_moves() {
        let mut c = ViewCache::<u64>::new();
        assert_eq!(c.get(7, 3, 10), Ok(None));
        c.put(7, 3, 10, 700);
        assert_eq!(c.get(7, 3, 10), Ok(Some(700)));
        // Another generation of the entry is another key.
        assert_eq!(c.get(7, 4, 10), Ok(None));
        // The count moved: stale, let go.
        assert_eq!(c.get(7, 3, 11), Err(()));
        assert_eq!(c.get(7, 3, 10), Ok(None));
    }

    #[test]
    fn view_cache_replaces_what_shares_a_slot() {
        let mut c = ViewCache::<u64>::new();
        c.put(1, 1, 0, 11);
        // A key on the same slot.
        let (i, g) = (2..)
            .map(|i| (i, 1))
            .find(|&(i, g)| ViewCache::<u64>::at(i, g) == ViewCache::<u64>::at(1, 1))
            .unwrap();
        c.put(i, g, 0, 22);
        assert_eq!(c.get(1, 1, 0), Ok(None));
        assert_eq!(c.get(i, g, 0), Ok(Some(22)));
    }

    #[test]
    fn span_cache_takes_only_at_the_same_count_and_clears() {
        let mut c = SpanCache::<[u32; 2], std::sync::Arc<u32>>::new();
        let v = std::sync::Arc::new(5);
        c.put([1, 2], 40, v.clone());
        assert_eq!(std::sync::Arc::strong_count(&v), 2);
        // Taken and put back: no count moved, nothing cloned.
        let got = c.take(&[1, 2], 40).unwrap();
        assert_eq!(std::sync::Arc::strong_count(&v), 2);
        c.put([1, 2], 40, got);
        // Another key misses and leaves it.
        assert!(c.take(&[9, 9], 40).is_none());
        assert_eq!(std::sync::Arc::strong_count(&v), 2);
        // The copies changed since: not handed out, and let go.
        assert!(c.take(&[1, 2], 41).is_none());
        assert_eq!(std::sync::Arc::strong_count(&v), 1);
        // Clear lets go of what is kept.
        c.put([1, 2], 41, v.clone());
        c.clear();
        assert_eq!(std::sync::Arc::strong_count(&v), 1);
    }
}
