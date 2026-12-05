//! Views made once per record in host slots of their own, which lists of tables name
//! (`DARNER_TABLE_STAGING=1`; off by default, and only with `DARNER_TABLE_LISTS=1`).
//!
//! A table that runs past the slots the host heap mirrors (`TableGroup::needs_snapshot`)
//! was a table of its own on every draw: all its entries made anew in dynamic slots. As a
//! list (`crate::draw`'s `listed_table`), its mirrored entries are the title's slots, and
//! each other entry is the slot staged here for its record: made the first time a list asks
//! for that record, then named by every list that asks again. The model is CNF-Larp's
//! (<https://git.gtahub.st/recklessfish/CNF-Larp>, GPL-3.0-or-later: views staged per
//! record, `tablefill.rs`).
//!
//! A staged slot is never written again. What a record's view is may change without its
//! bytes changing: a texture's host copy made late, slots evicted, a resource released
//! (`crate::descriptor::VIEW_EPOCH`), a buffer's shadow moved (`crate::shadow::changes`).
//! When either count moves, or the cache is full, every staged slot goes stale: a stale slot
//! is no longer handed out, and is given back once no list that named it is left unrun (each
//! list holds the slots it named until its submission has run, as its dynamic slots).

use std::collections::HashMap;
use std::sync::Mutex;

/// What makes a record's view: the record's three words (tag, view, generation).
pub(crate) type Record = [u32; 3];

/// The record of a slot that holds no view (a null slot; a view's record starts with its tag).
pub(crate) const NULL: Record = [0, 0, 1];

/// The staged slots one cache holds at most before all go stale.
const MOST: usize = 8192;

/// Whether tables past the mirrored slots are made as lists of staged slots.
pub(crate) fn on() -> bool {
    darner_shader::emit::table_lists() && crate::asked_for!("DARNER_TABLE_STAGING")
}

/// The staged slots of one host heap.
#[derive(Default)]
struct Cache {
    /// The counts the live slots were made at (`VIEW_EPOCH`, shadow changes).
    epoch: (u64, u64),
    /// A record's slot and how many unrun lists hold it.
    live: HashMap<Record, (u32, u32)>,
    /// A live slot's record.
    records: HashMap<u32, Record>,
    /// Stale slots still held, and by how many lists.
    stale: HashMap<u32, u32>,
}

impl Cache {
    /// The counts are `epoch` now: if they moved, or the cache is full, every live slot goes
    /// stale. Returns whether they did, and the stale slots no list holds, to give back.
    fn renew(&mut self, epoch: (u64, u64)) -> (bool, Vec<u32>) {
        if epoch == self.epoch && self.live.len() < MOST {
            return (false, Vec::new());
        }
        self.epoch = epoch;
        self.records.clear();
        let mut free = Vec::new();
        for (_, (slot, holders)) in self.live.drain() {
            if holders == 0 {
                free.push(slot);
            } else {
                self.stale.insert(slot, holders);
            }
        }
        (true, free)
    }

    /// The live slots no list holds, taken out to be given back (the heap has no free slot:
    /// a table of its own needs them more than a record that may come again).
    fn idle(&mut self) -> Vec<u32> {
        let free: Vec<u32> = self.live.values().filter(|&&(_, holders)| holders == 0).map(|&(slot, _)| slot).collect();
        self.live.retain(|_, &mut (_, holders)| holders > 0);
        free.iter().for_each(|slot| {
            self.records.remove(slot);
        });
        free
    }

    /// The live slot of `record`, held once more.
    fn take(&mut self, record: &Record) -> Option<u32> {
        let (slot, holders) = self.live.get_mut(record)?;
        *holders += 1;
        Some(*slot)
    }

    /// `slot`, made for `record` at `epoch`, becomes its live slot, held once. False (the
    /// caller keeps the slot as a list's own): the counts moved since, or another list
    /// staged the record first.
    fn put(&mut self, record: Record, slot: u32, epoch: (u64, u64)) -> bool {
        if epoch != self.epoch || self.live.contains_key(&record) {
            return false;
        }
        self.live.insert(record, (slot, 1));
        self.records.insert(slot, record);
        true
    }

    /// A list that held `slot` has run. Returns the slot if it is stale and no list holds it
    /// any more.
    fn let_go(&mut self, slot: u32) -> Option<u32> {
        if let Some(record) = self.records.get(&slot) {
            if let Some((_, holders)) = self.live.get_mut(record) {
                *holders = holders.saturating_sub(1);
            }
            return None;
        }
        let holders = self.stale.get_mut(&slot)?;
        *holders -= 1;
        if *holders > 0 {
            return None;
        }
        self.stale.remove(&slot);
        Some(slot)
    }
}

/// The caches, by title heap and host heap id.
static CACHES: Mutex<Option<HashMap<(usize, u64), Cache>>> = Mutex::new(None);

/// Since the last line: records asked for, found staged, staged anew, times the slots
/// went stale.
static COUNTS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

fn epoch() -> (u64, u64) {
    (crate::descriptor::VIEW_EPOCH.load(std::sync::atomic::Ordering::SeqCst), crate::shadow::changes())
}

fn with<R>(heap: usize, id: u64, f: impl FnOnce(&mut Cache) -> R) -> R {
    let mut caches = CACHES.lock().unwrap_or_else(|e| e.into_inner());
    f(caches.get_or_insert_with(HashMap::new).entry((heap, id)).or_default())
}

/// Gives `slots` of host heap `id` of title heap `heap` back, as a list's dynamic slots
/// are.
fn give_back(heap: usize, id: u64, slots: &[u32]) {
    if !slots.is_empty() {
        let ranges: Vec<(usize, u64, u32, u32)> = slots.iter().map(|&s| (heap, id, s, 1)).collect();
        crate::descriptor::release_dynamic_batch(&ranges, true);
    }
}

/// The staged slots of `records` in host heap `host` of title heap `heap`, in their order;
/// `make(slot, k)` makes slot `slot` the view of `records[k]` (one not staged yet), and says
/// whether it may be staged (false: what it made is for this list only). Each slot
/// returned with `true` is held by the caller's list until [`let_go`]; with `false` it is
/// the list's own, given back as its dynamic slots are. `None`: no slot was free.
pub(crate) fn slots(
    heap: usize,
    host: &crate::descriptor::host::HostHeap,
    records: &[Record],
    mut make: impl FnMut(u32, usize) -> bool,
) -> Option<Vec<(u32, bool)>> {
    use std::sync::atomic::Ordering::Relaxed;
    let id = host.id();
    let now = epoch();
    let (flushed, free, found) = with(heap, id, |cache| {
        let (flushed, free) = cache.renew(now);
        let found: Vec<Option<u32>> = records.iter().map(|r| cache.take(r)).collect();
        (flushed, free, found)
    });
    if flushed {
        COUNTS[3].fetch_add(1, Relaxed);
    }
    give_back(heap, id, &free);
    COUNTS[0].fetch_add(records.len() as u64, Relaxed);
    let mut out: Vec<(u32, bool)> = Vec::with_capacity(records.len());
    let mut made: Vec<usize> = Vec::new();
    for (k, slot) in found.iter().enumerate() {
        if let Some(slot) = *slot {
            out.push((slot, true));
            continue;
        }
        let slot = host.dynamic(1).or_else(|| {
            // No room: the idle staged slots back, and once more.
            let idle = with(heap, id, Cache::idle);
            give_back(heap, id, &idle);
            (!idle.is_empty()).then(|| host.dynamic(1)).flatten()
        });
        let Some(slot) = slot else {
            // No room: what this took is let go, what it made given back.
            let held: Vec<u32> = out.iter().filter(|o| o.1).map(|o| o.0).collect();
            let own: Vec<u32> = out.iter().filter(|o| !o.1).map(|o| o.0).collect();
            held.iter().for_each(|&s| let_go(heap, id, s));
            give_back(heap, id, &own);
            return None;
        };
        out.push((slot, false));
        if make(slot, k) {
            made.push(k);
        }
    }
    COUNTS[1].fetch_add(found.iter().flatten().count() as u64, Relaxed);
    if !made.is_empty() {
        with(heap, id, |cache| {
            for &k in &made {
                out[k].1 = cache.put(records[k], out[k].0, now);
            }
        });
        COUNTS[2].fetch_add(made.iter().filter(|&&k| out[k].1).count() as u64, Relaxed);
    }
    Some(out)
}

/// A list that held staged `slot` has run.
pub(crate) fn let_go(heap: usize, id: u64, slot: u32) {
    if let Some(slot) = with(heap, id, |cache| cache.let_go(slot)) {
        give_back(heap, id, &[slot]);
    }
}

/// For the frame line.
pub(crate) fn log(frames: f64) {
    if !on() {
        return;
    }
    let c = COUNTS.each_ref().map(|a| a.swap(0, std::sync::atomic::Ordering::Relaxed) as f64 / frames.max(1.0));
    tracing::info!(
        "staged views of tables (DARNER_TABLE_STAGING=1), per frame: {:.0} records asked for, {:.0} found staged, {:.0} staged anew, all stale {:.1} times",
        c[0],
        c[1],
        c[2],
        c[3]
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A record staged once is found again while the counts stay; a stale slot is given back
    /// only once the last list that held it has run, and a live one never.
    #[test]
    fn a_staged_slot_lives_until_stale_and_let_go() {
        let (a, b) = ([1, 2, 3], [1, 5, 3]);
        let mut cache = Cache::default();
        assert_eq!(cache.renew((1, 0)), (true, vec![]));
        assert_eq!(cache.renew((1, 0)), (false, vec![]));
        assert_eq!(cache.take(&a), None);
        assert!(cache.put(a, 10, (1, 0)));
        assert!(!cache.put(a, 11, (1, 0)), "staged first by another list");
        assert!(cache.put(b, 12, (1, 0)));
        assert_eq!(cache.take(&a), Some(10));
        // Slot 10 held twice, 12 once; 12 let go: live, kept.
        assert_eq!(cache.let_go(12), None);
        // Out of room: the idle 12 is taken back, the held 10 is not.
        assert_eq!(cache.idle(), vec![12]);
        assert_eq!(cache.let_go(12), None, "no longer staged");
        assert!(cache.put(b, 12, (1, 0)));
        assert_eq!(cache.let_go(12), None);
        // The counts move: 12 is held by none and given back, 10 goes stale.
        assert_eq!(cache.renew((2, 0)), (true, vec![12]));
        assert_eq!(cache.take(&a), None);
        assert!(!cache.put(a, 13, (1, 0)), "made at the counts before");
        assert_eq!(cache.let_go(10), None);
        assert_eq!(cache.let_go(10), Some(10));
        assert_eq!(cache.let_go(10), None, "given back once");
    }
}
