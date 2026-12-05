//! Descriptor tables the title says it filled (`DARNER_TABLEFILL=1`; off
//! unless set). Ported from CNF's `tablefill.rs` (larp-gpu), the transient
//! half only.
//!
//! The title fills a transient table whole in one call
//! (`descriptor_table_fill`, `cctx_descriptor_table_fill_impl`: binding
//! block, layout, table) and binds it right after, on the same thread.
//! Nothing writes the table after the fill, and a table bound again with no
//! fill before it is the same table: the title forgets its cached tables at
//! every list begin and kick. The front end hooks both entries
//! (`darner_hle::tablefill`); each fill leaves a note for its thread
//! ([`filled`]) that the bind of that very address takes ([`tag`],
//! [`untag`]).
//!
//! What it buys: each table a list binds carries a version
//! ([`ListTables`]): new at a bind just filled, the same at a bind of the
//! same address with no fill. A draw whose table entries were all brought up
//! to date for the same version, by the same program's plan, with nothing
//! recorded in the host list since, skips them as a group
//! (`crate::draw`'s `tables`), where each entry would otherwise read its
//! record and look itself up again (`DARNER_TABLE_SAME`'s cache, which this
//! needs on). Tables nothing described (the persistent tables of the
//! title's global blocks, anything bound with no fill seen) go the way they
//! went before.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

/// The bind's slot word carries this bit when the bind's table was just
/// filled on the title's thread (the lists whose calls are only written
/// down, `crate::list::thin`, run the bind on a thread of ours).
const FILLED: u32 = 1 << 31;

/// Hooks placed: the switch was on and both fill entries matched.
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Whether the switch asks for it (`DARNER_TABLEFILL=1`).
pub fn wanted() -> bool {
    std::env::var_os("DARNER_TABLEFILL").is_some_and(|v| v == "1")
}

/// The front end placed the hooks of both fill functions.
pub fn placed() {
    ACTIVE.store(true, Relaxed);
}

/// Whether binds are described (the hooks are placed).
#[inline]
pub(crate) fn active() -> bool {
    ACTIVE.load(Relaxed)
}

thread_local! {
    /// The thread's last fill no bind has taken: the table's address (0:
    /// none).
    static NOTE: Cell<u64> = const { Cell::new(0) };
}

/// The title is filling the table at `table` whole (called at the fill's
/// entry, on the thread that fills; the bind follows the fill's return on
/// that thread). A fill with no bind after it leaves a note the next fill
/// replaces.
pub fn filled(table: u64) {
    FILLS.fetch_add(1, Relaxed);
    NOTE.set(table);
}

/// Whether the calling thread's last fill was of `table`; the note is taken.
fn noted(table: u64) -> bool {
    let at = NOTE.get();
    at != 0 && at == table && {
        NOTE.set(0);
        true
    }
}

/// The slot word of a table bind made by the title now: [`FILLED`] set if
/// the table was just filled on this thread.
#[inline]
pub(crate) fn tag(slot: u32, table: u64) -> u32 {
    if active() && noted(table) { slot | FILLED } else { slot }
}

/// The slot of a bind's slot word, and whether its table was just filled
/// (the tag, or a note of this thread's when the bind runs at the title's
/// call).
#[inline]
pub(crate) fn untag(slot: u32, table: u64) -> (u32, bool) {
    if slot & FILLED != 0 {
        (slot & !FILLED, true)
    } else {
        (slot, noted(table))
    }
}

/// A group of a plan's direct table entries brought up to date: the plan,
/// the group, graphics or compute, the table's version, the title heap, the
/// depth target the draw only tests.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct GroupKey {
    pub plan: usize,
    pub group: usize,
    pub compute: bool,
    pub version: u64,
    pub heap: usize,
    pub depth: usize,
}

impl GroupKey {
    fn at(&self) -> usize {
        let h = (self.plan as u64 ^ (self.group as u64).rotate_left(29) ^ self.version.rotate_left(13))
            .wrapping_mul(0x9e37_79b9_7f4a_7c15);
        (h >> (64 - 6)) as usize
    }
}

/// What one title list knows of its tables' versions.
#[derive(Default)]
pub(crate) struct ListTables {
    /// Table address → version, for the binds of the list.
    at: std::collections::HashMap<u64, u64, std::hash::BuildHasherDefault<crate::host::AddressHash>>,
    /// The version bound at each root slot (0: nothing described), graphics
    /// and compute.
    slots: [Vec<u64>; 2],
    next: u64,
    /// Groups brought up to date: key, the host list's epoch after, whether
    /// an entry read the tested depth target. Direct-mapped, 64.
    done: Vec<(GroupKey, u64, bool)>,
    /// Counts not yet in the totals: filled binds, described rebinds, groups
    /// skipped, entries skipped.
    counts: [u64; 4],
}

impl ListTables {
    /// The list is reset: nothing it knew holds.
    pub(crate) fn reset(&mut self) {
        for (total, mine) in TOTALS.iter().zip(&mut self.counts) {
            if *mine != 0 {
                total.fetch_add(std::mem::take(mine), Relaxed);
            }
        }
        self.at.clear();
        self.slots[0].clear();
        self.slots[1].clear();
        self.done.clear();
        line();
    }

    /// The title bound the table at `table` at root `slot`.
    pub(crate) fn bound(&mut self, compute: bool, slot: u32, table: u64, filled: bool) {
        let version = if filled {
            self.next += 1;
            self.at.insert(table, self.next);
            self.counts[0] += 1;
            self.next
        } else {
            match self.at.get(&table) {
                Some(&v) => {
                    self.counts[1] += 1;
                    v
                }
                None => 0,
            }
        };
        let s = &mut self.slots[usize::from(compute)];
        let i = slot as usize;
        if s.len() <= i {
            if version == 0 {
                return;
            }
            s.resize(i + 1, 0);
        }
        s[i] = version;
    }

    /// The version of the table bound at root `slot` (0: not described).
    pub(crate) fn version(&self, compute: bool, slot: u8) -> u64 {
        self.slots[usize::from(compute)].get(usize::from(slot)).copied().unwrap_or(0)
    }

    /// Whether the group `key` was brought up to date at `epoch`, and if so
    /// whether it read the tested depth target.
    pub(crate) fn done(&self, key: &GroupKey, epoch: u64) -> Option<bool> {
        let (k, e, depth) = self.done.get(key.at())?;
        (k == key && *e == epoch && k.version != 0).then_some(*depth)
    }

    /// The group `key` is up to date at `epoch`.
    pub(crate) fn note_done(&mut self, key: GroupKey, epoch: u64, depth: bool) {
        if self.done.is_empty() {
            self.done.resize(64, (GroupKey::default(), u64::MAX, false));
        }
        let at = key.at();
        self.done[at] = (key, epoch, depth);
    }

    /// A group of `entries` direct entries was skipped.
    pub(crate) fn skipped(&mut self, entries: u64) {
        self.counts[2] += 1;
        self.counts[3] += entries;
    }
}

static FILLS: AtomicU64 = AtomicU64::new(0);
static TOTALS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static LAST_LINE: AtomicU64 = AtomicU64::new(0);

/// Every 600 frames: what was described and skipped since.
fn line() {
    let frame = crate::frame::current();
    let last = LAST_LINE.load(Relaxed);
    if frame < last + 600 || LAST_LINE.compare_exchange(last, frame, Relaxed, Relaxed).is_err() {
        return;
    }
    let frames = (frame - last).max(1) as f64;
    let fills = FILLS.swap(0, Relaxed) as f64 / frames;
    let [a, b, c, d] = std::array::from_fn(|i| TOTALS[i].swap(0, Relaxed) as f64 / frames);
    tracing::info!(
        "descriptor tables from the title's fills (DARNER_TABLEFILL) per frame: {fills:.0} fills, {a:.0} binds just \
         filled, {b:.0} rebinds of a filled table, {c:.0} groups of entries skipped ({d:.0} entries)"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fill_tags_its_own_bind_only() {
        ACTIVE.store(true, Relaxed);
        filled(0x1000);
        assert_eq!(tag(3, 0x2000), 3);
        assert_eq!(tag(3, 0x1000), 3 | FILLED);
        // Taken: a second bind is not just filled.
        assert_eq!(tag(3, 0x1000), 3);
        assert_eq!(untag(3 | FILLED, 0x1000), (3, true));
        filled(0x3000);
        assert_eq!(untag(4, 0x3000), (4, true));
        assert_eq!(untag(4, 0x3000), (4, false));
    }

    #[test]
    fn versions_follow_fills_and_rebinds() {
        let mut t = ListTables::default();
        t.bound(false, 2, 0x1000, false);
        assert_eq!(t.version(false, 2), 0);
        t.bound(false, 2, 0x1000, true);
        let v = t.version(false, 2);
        assert_ne!(v, 0);
        t.bound(true, 1, 0x1000, false);
        assert_eq!(t.version(true, 1), v);
        t.bound(false, 2, 0x1000, true);
        assert_ne!(t.version(false, 2), v);
        let key = GroupKey { plan: 1, group: 0, compute: false, version: t.version(false, 2), heap: 9, depth: 0 };
        assert_eq!(t.done(&key, 5), None);
        t.note_done(key, 5, true);
        assert_eq!(t.done(&key, 5), Some(true));
        assert_eq!(t.done(&key, 6), None);
        t.reset();
        assert_eq!(t.version(false, 2), 0);
        assert_eq!(t.done(&key, 5), None);
    }
}
