//! Tables of their own kept across frames (`DARNER_TABLE_KEPT=1`; off by default, and not
//! with `DARNER_SHARED_TABLES=1`).
//!
//! A table that runs past the slots the host heap mirrors (`crate::draw`'s
//! `TableGroup::needs_snapshot`) is a table of its own: made afresh in dynamic slots by
//! every list that binds it, every frame (about 9,000 a frame at standstill, 2.9 us each),
//! though the title wrote most of them once and binds them every frame. Here such a table,
//! once made whole (every entry made, no constant view, no copy of the list's), keeps its
//! slots: a list that binds the same table with the same records uses them, as it uses a
//! table it made earlier itself, and brings what they show up to date for its draws.
//!
//! What a record's host descriptor is may change without its words changing: a texture's
//! host copy made late or let go, slots evicted, a resource released
//! (`crate::descriptor::VIEW_EPOCH`), a buffer's copy replaced (`crate::shadow::changes`),
//! a texture shown from another level, and the two events above told again once done
//! ([`moved`]). When one of the three counts moved since a kept table was last looked at,
//! what each of its entries rests on now (`crate::descriptor::host::backing_of`) is
//! compared with what it rested on when made: all the same, it is used and the counts
//! noted; otherwise it is dropped.
//!
//! Slots: each holds its own reference to what it shows. A kept table's slots stay while it
//! is kept, and while any list that used it has not run (each list holds it, as its dynamic
//! slots, until its submission has run or the list is reset). A dropped table's slots go
//! back once no list holds it. Tables no list holds go back after [`IDLE_FRAMES`] frames
//! unused, the least recently used first when more than [`MOST`] slots would be held, and
//! all of a heap's when it has no free slot.

use std::collections::HashMap;
use std::sync::RwLock;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed, Ordering::SeqCst};

/// Title heap, host heap id, the table, its slot count, a hash of its records.
pub(crate) type Key = (usize, u64, u64, u32, u64);

/// The counts a kept table was last found right at: `VIEW_EPOCH`, buffer copy changes,
/// [`MOVED`].
pub(crate) type Stamp = (u64, u64, u64);

/// A run of slots to give back: title heap, host heap id, first slot, count.
type Run = (usize, u64, u32, u32);

/// A list's hold on a kept table: shard, title heap, host heap id, first slot.
pub(crate) type Held = (u8, usize, u64, u32);

/// The slots kept tables hold at most.
const MOST: u64 = 131_072;

/// Frames a table no list holds is kept unused.
const IDLE_FRAMES: u64 = 120;

const SHARDS: usize = 8;

/// Whether tables past the host's copy are kept across frames.
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("DARNER_TABLE_KEPT") && !crate::draw::shared_tables())
}

/// Moved where what a view shows changed and neither other count told it after the change.
static MOVED: AtomicU64 = AtomicU64::new(0);

/// What a view shows may have changed since: kept tables look again.
pub(crate) fn moved() {
    MOVED.fetch_add(1, SeqCst);
}

/// The counts now. (Read before what they guard is looked at.)
pub(crate) fn stamp() -> Stamp {
    (crate::descriptor::VIEW_EPOCH.load(SeqCst), crate::shadow::changes(), MOVED.load(SeqCst))
}

struct Kept {
    first: u32,
    n: u32,
    /// Lists that used it and have not run.
    users: AtomicU32,
    stamp: Stamp,
    /// What each entry rested on when made ([`crate::descriptor::host::backing_of`]).
    backing: Box<[usize]>,
    last_frame: AtomicU64,
}

#[derive(Default)]
struct Shard {
    live: HashMap<Key, Kept>,
    /// A live table's (title heap, host heap id, first slot) → its key.
    by_first: HashMap<(usize, u64, u32), Key>,
    /// Dropped tables lists still hold: (title heap, host heap id, first slot) → slot count,
    /// holders.
    stale: HashMap<(usize, u64, u32), (u32, u32)>,
}

impl Shard {
    /// Takes the live tables no list holds that `gone` picks out; their runs.
    fn evict(&mut self, mut gone: impl FnMut(&Key, &Kept) -> bool) -> Vec<Run> {
        let mut runs = Vec::new();
        let by_first = &mut self.by_first;
        self.live.retain(|key, kept| {
            if kept.users.load(Relaxed) > 0 || !gone(key, kept) {
                return true;
            }
            by_first.remove(&(key.0, key.1, kept.first));
            runs.push((key.0, key.1, kept.first, kept.n));
            false
        });
        runs
    }
}

/// What [`Keep::find`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Found {
    /// Kept, the counts as they were: its first slot.
    Ready(u32),
    /// Kept, looked at again and right: its first slot.
    Checked(u32),
    /// Kept, but no longer right: dropped.
    Dropped,
    Missing,
}

pub(crate) struct Keep {
    shards: [RwLock<Shard>; SHARDS],
    /// Slots held by live and dropped tables.
    held: AtomicU64,
}

fn read(shard: &RwLock<Shard>) -> std::sync::RwLockReadGuard<'_, Shard> {
    shard.read().unwrap_or_else(|e| e.into_inner())
}

fn write(shard: &RwLock<Shard>) -> std::sync::RwLockWriteGuard<'_, Shard> {
    shard.write().unwrap_or_else(|e| e.into_inner())
}

fn shard_of(key: &Key) -> usize {
    let h = (key.4 ^ key.2.rotate_left(29) ^ u64::from(key.3)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (h >> 61) as usize % SHARDS
}

impl Keep {
    fn new() -> Self {
        Self { shards: std::array::from_fn(|_| RwLock::new(Shard::default())), held: AtomicU64::new(0) }
    }

    /// The kept table of `key`, held once more if found; `backing_now(k)` tells what entry
    /// `k` rests on now, asked only if the counts moved since it was last found right
    /// (`now`, read before). Also the runs to give back.
    fn find(&self, key: &Key, now: Stamp, frame: u64, mut backing_now: impl FnMut(u32) -> Option<usize>) -> (u8, Found, Vec<Run>) {
        let at = shard_of(key);
        let shard = &self.shards[at];
        let (first, backing) = {
            let s = read(shard);
            let Some(kept) = s.live.get(key) else {
                return (at as u8, Found::Missing, Vec::new());
            };
            if kept.stamp == now {
                kept.users.fetch_add(1, Relaxed);
                kept.last_frame.store(frame, Relaxed);
                return (at as u8, Found::Ready(kept.first), Vec::new());
            }
            (kept.first, kept.backing.clone())
        };
        // (Outside the lock: the looks may take other locks.)
        let right = backing.iter().enumerate().all(|(k, &was)| backing_now(k as u32) == Some(was));
        let mut s = write(shard);
        let Some(kept) = s.live.get_mut(key).filter(|kept| kept.first == first) else {
            return (at as u8, Found::Missing, Vec::new());
        };
        if right {
            kept.stamp = now;
            kept.users.fetch_add(1, Relaxed);
            kept.last_frame.store(frame, Relaxed);
            return (at as u8, Found::Checked(first), Vec::new());
        }
        let n = kept.n;
        let users = kept.users.load(Relaxed);
        s.live.remove(key);
        s.by_first.remove(&(key.0, key.1, first));
        if users == 0 {
            self.held.fetch_sub(u64::from(n), Relaxed);
            return (at as u8, Found::Dropped, vec![(key.0, key.1, first, n)]);
        }
        s.stale.insert((key.0, key.1, first), (n, users));
        (at as u8, Found::Dropped, Vec::new())
    }

    /// The table of `key`, made at `first` from the counts `at` (read before it was made),
    /// its entries resting on `backing`, is kept, held once by its list: its shard. `None`
    /// (the list keeps the slots as its own): another list kept it first, or no room. Also
    /// the runs to give back.
    fn add(&self, key: Key, first: u32, at: Stamp, backing: Box<[usize]>, frame: u64) -> (Option<u8>, Vec<Run>) {
        let n = key.3;
        let mut runs = Vec::new();
        if self.held.load(Relaxed) + u64::from(n) > MOST {
            runs = self.least_used(u64::from(n));
            if self.held.load(Relaxed) + u64::from(n) > MOST {
                return (None, runs);
            }
        }
        let i = shard_of(&key);
        let mut s = write(&self.shards[i]);
        if s.live.contains_key(&key) {
            return (None, runs);
        }
        s.by_first.insert((key.0, key.1, first), key);
        s.live.insert(
            key,
            Kept { first, n, users: AtomicU32::new(1), stamp: at, backing, last_frame: AtomicU64::new(frame) },
        );
        self.held.fetch_add(u64::from(n), Relaxed);
        (Some(i as u8), runs)
    }

    /// A list that held the kept table at `first` has run (or is reset): the run to give
    /// back if it was dropped and no list holds it any more.
    fn let_go(&self, (at, heap, id, first): Held) -> Option<Run> {
        let shard = &self.shards[usize::from(at) % SHARDS];
        {
            let s = read(shard);
            if let Some(kept) = s.by_first.get(&(heap, id, first)).and_then(|key| s.live.get(key)) {
                let _ = kept.users.fetch_update(Relaxed, Relaxed, |u| u.checked_sub(1));
                return None;
            }
        }
        let mut s = write(shard);
        // (Dropped meanwhile, or not.)
        if let Some(kept) = s.by_first.get(&(heap, id, first)).copied().and_then(|key| s.live.get(&key)) {
            let _ = kept.users.fetch_update(Relaxed, Relaxed, |u| u.checked_sub(1));
            return None;
        }
        let (n, holders) = s.stale.get_mut(&(heap, id, first))?;
        *holders -= 1;
        if *holders > 0 {
            return None;
        }
        let n = *n;
        s.stale.remove(&(heap, id, first));
        self.held.fetch_sub(u64::from(n), Relaxed);
        Some((heap, id, first, n))
    }

    /// The tables no list holds that `gone` picks out, taken from every shard.
    fn evict(&self, mut gone: impl FnMut(&Key, &Kept) -> bool) -> Vec<Run> {
        let mut runs = Vec::new();
        for shard in &self.shards {
            runs.extend(write(shard).evict(&mut gone));
        }
        let slots: u64 = runs.iter().map(|r| u64::from(r.3)).sum();
        self.held.fetch_sub(slots, Relaxed);
        runs
    }

    /// Tables no list holds, the least recently used first, until `room` more slots fit.
    fn least_used(&self, room: u64) -> Vec<Run> {
        let mut idle: Vec<(u64, Key)> = Vec::new();
        for shard in &self.shards {
            let s = read(shard);
            idle.extend(
                s.live.iter().filter(|(_, k)| k.users.load(Relaxed) == 0).map(|(key, k)| (k.last_frame.load(Relaxed), *key)),
            );
        }
        idle.sort_unstable_by_key(|&(frame, _)| frame);
        let mut runs = Vec::new();
        for (_, key) in idle {
            if self.held.load(Relaxed) + room <= MOST {
                break;
            }
            let mut s = write(&self.shards[shard_of(&key)]);
            let taken = s.evict(|k, _| *k == key);
            drop(s);
            for run in taken {
                self.held.fetch_sub(u64::from(run.3), Relaxed);
                runs.push(run);
            }
        }
        runs
    }

    fn held(&self) -> u64 {
        self.held.load(Relaxed)
    }
}

static KEEP: std::sync::LazyLock<Keep> = std::sync::LazyLock::new(Keep::new);

/// Since the last line: kept tables used (found ready or right), made, looked at again
/// and right, dropped.
static COUNTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// The frame tables were last let go unused at.
static SWEPT: AtomicU64 = AtomicU64::new(0);

/// Gives `runs` back, as a list's dynamic slots go back once it has run.
fn give_back(runs: &[Run]) {
    crate::descriptor::release_dynamic_batch(runs, true);
}

/// The kept table of `key`, held once more by the caller's list until [`let_go`]: its
/// shard and first slot. `view_at(k)`: the view entry `k` names now (`None`: none).
pub(crate) fn find(key: &Key, mut view_at: impl FnMut(u32) -> Option<crate::descriptor::View>) -> Option<(u8, u32)> {
    let now = stamp();
    let (at, found, runs) = KEEP.find(key, now, crate::frame::current(), |k| match view_at(k) {
        Some(view) => crate::descriptor::host::backing_of(&view),
        None => Some(0),
    });
    give_back(&runs);
    match found {
        Found::Ready(first) => {
            COUNTS[0].fetch_add(1, Relaxed);
            Some((at, first))
        }
        Found::Checked(first) => {
            COUNTS[0].fetch_add(1, Relaxed);
            COUNTS[2].fetch_add(1, Relaxed);
            Some((at, first))
        }
        Found::Dropped => {
            COUNTS[3].fetch_add(1, Relaxed);
            None
        }
        Found::Missing => None,
    }
}

/// The table of `key`, made in dynamic slots from `first` on from the counts `at` (read
/// before it was made), with its entries resting on `backing`, is kept, held once by the
/// caller's list until [`let_go`]: its shard. `None`: the list keeps the slots as its own.
pub(crate) fn add(key: Key, first: u32, at: Stamp, backing: Box<[usize]>) -> Option<u8> {
    let (kept, runs) = KEEP.add(key, first, at, backing, crate::frame::current());
    give_back(&runs);
    if kept.is_some() {
        COUNTS[1].fetch_add(1, Relaxed);
    }
    kept
}

/// The caller's list has run, or is reset or let go: its holds on kept tables end. Once
/// a frame, the tables no list held for [`IDLE_FRAMES`] frames go back.
pub(crate) fn let_go(held: &mut Vec<Held>) {
    let mut runs: Vec<Run> = held.drain(..).filter_map(|h| KEEP.let_go(h)).collect();
    let frame = crate::frame::current();
    let swept = SWEPT.load(Relaxed);
    if swept != frame && SWEPT.compare_exchange(swept, frame, Relaxed, Relaxed).is_ok() {
        runs.extend(KEEP.evict(|_, kept| frame.saturating_sub(kept.last_frame.load(Relaxed)) > IDLE_FRAMES));
    }
    give_back(&runs);
}

/// The host heap `host` of title heap `heap` has no free slot: the kept tables no list
/// holds go back to it. Whether there were any.
pub(crate) fn room(heap: usize, host: &crate::descriptor::host::HostHeap) -> bool {
    let id = host.id();
    let runs = KEEP.evict(|key, _| key.0 == heap && key.1 == id);
    for &(_, id, first, n) in &runs {
        host.release(id, first, n, true);
    }
    !runs.is_empty()
}

/// For the descriptor tables' line: what kept tables did per frame over `frames`.
pub(crate) fn line(frames: f64) -> String {
    if !on() {
        return String::new();
    }
    let c = COUNTS.each_ref().map(|a| a.swap(0, Relaxed) as f64 / frames.max(1.0));
    format!(
        "; kept (DARNER_TABLE_KEPT): {:.0} used, {:.0} made, {:.0} looked at again, {:.0} dropped, {} slots held",
        c[0],
        c[1],
        c[2],
        c[3],
        KEEP.held()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAP: usize = 0x1000;
    const ID: u64 = 7;

    fn key(table: u64, n: u32) -> Key {
        (HEAP, ID, table, n, table.wrapping_mul(31))
    }

    fn held(shard: u8, first: u32) -> Held {
        (shard, HEAP, ID, first)
    }

    /// Found while the counts stay; let go by its lists, kept; held by none, it goes back
    /// once unused long enough.
    #[test]
    fn kept_found_let_go_and_aged() {
        let keep = Keep::new();
        let a = key(0x100, 4);
        let s0 = (1, 1, 0);
        assert_eq!(keep.find(&a, s0, 1, |_| Some(0)).1, Found::Missing);
        let (shard, runs) = keep.add(a, 500, s0, vec![1, 2, 3, 4].into(), 1);
        let shard = shard.expect("kept");
        assert!(runs.is_empty());
        assert_eq!(keep.add(a, 600, s0, vec![1, 2, 3, 4].into(), 1).0, None, "kept first by another list");
        assert_eq!(keep.held(), 4);
        // Ready: nothing is asked about its entries.
        assert_eq!(keep.find(&a, s0, 2, |_| panic!("asked")).1, Found::Ready(500));
        assert_eq!(keep.let_go(held(shard, 500)), None);
        assert_eq!(keep.let_go(held(shard, 500)), None);
        // Held by none now: aged out after the idle frames, not before.
        assert!(keep.evict(|_, k| 100u64.saturating_sub(k.last_frame.load(Relaxed)) > IDLE_FRAMES).is_empty());
        let runs = keep.evict(|_, k| 200u64.saturating_sub(k.last_frame.load(Relaxed)) > IDLE_FRAMES);
        assert_eq!(runs, vec![(HEAP, ID, 500, 4)]);
        assert_eq!(keep.held(), 0);
        assert_eq!(keep.find(&a, s0, 201, |_| Some(0)).1, Found::Missing);
    }

    /// A table a list holds is never taken back, by age, by room or by the cap.
    #[test]
    fn held_tables_stay() {
        let keep = Keep::new();
        let a = key(0x200, 2);
        let shard = keep.add(a, 10, (0, 0, 0), vec![0, 0].into(), 1).0.unwrap();
        assert!(keep.evict(|_, _| true).is_empty());
        assert!(keep.least_used(MOST).is_empty());
        assert_eq!(keep.let_go(held(shard, 10)), None);
        assert_eq!(keep.evict(|k, _| k.0 == HEAP && k.1 == ID), vec![(HEAP, ID, 10, 2)]);
    }

    /// Over the cap, the least recently used tables no list holds go first; with no room
    /// left the new table is not kept.
    #[test]
    fn cap_takes_least_used() {
        let keep = Keep::new();
        let half = (MOST / 2) as u32;
        let (old, new) = (key(0x300, half), key(0x400, half));
        let s = (0, 0, 0);
        let i = keep.add(old, 0, s, vec![0; half as usize].into(), 5).0.unwrap();
        let j = keep.add(new, half, s, vec![0; half as usize].into(), 9).0.unwrap();
        assert_eq!(keep.let_go(held(i, 0)), None);
        assert_eq!(keep.let_go(held(j, half)), None);
        // 16 more slots: the older table goes.
        let third = key(0x500, 16);
        let (k, runs) = keep.add(third, MOST as u32, s, vec![0; 16].into(), 10);
        assert!(k.is_some());
        assert_eq!(runs, vec![(HEAP, ID, 0, half)]);
        assert_eq!(keep.find(&new, s, 11, |_| Some(0)).1, Found::Ready(half));
        // All held now: no room for more.
        assert_eq!(keep.add(key(0x600, half), 1 << 20, s, vec![0; half as usize].into(), 12).0, None);
    }

    /// The counts moved: entries resting on the same as when made, the table is used and
    /// noted at the new counts; one changed, it is dropped, its slots back once its last
    /// list has run.
    #[test]
    fn moved_counts_look_again() {
        let keep = Keep::new();
        let a = key(0x700, 3);
        let s0 = (1, 1, 1);
        let shard = keep.add(a, 40, s0, vec![11, 0, 13].into(), 1).0.unwrap();
        let s1 = (2, 1, 1);
        let mut asked = 0;
        let backing = [11, 0, 13];
        assert_eq!(
            keep.find(&a, s1, 2, |k| {
                asked += 1;
                Some(backing[k as usize])
            })
            .1,
            Found::Checked(40)
        );
        assert_eq!(asked, 3);
        // Noted: not asked again at the same counts.
        assert_eq!(keep.find(&a, s1, 2, |_| panic!("asked")).1, Found::Ready(40));
        // Three holders now. The counts move and an entry rests on another copy.
        let s2 = (2, 2, 1);
        let (_, found, runs) = keep.find(&a, s2, 3, |k| Some(if k == 2 { 14 } else { backing[k as usize] }));
        assert_eq!(found, Found::Dropped);
        assert!(runs.is_empty(), "held by lists");
        assert_eq!(keep.find(&a, s2, 3, |_| Some(0)).1, Found::Missing);
        // A new table of the key may be kept at other slots meanwhile.
        assert!(keep.add(a, 80, s2, vec![11, 0, 14].into(), 3).0.is_some());
        assert_eq!(keep.let_go(held(shard, 40)), None);
        assert_eq!(keep.let_go(held(shard, 40)), None);
        assert_eq!(keep.let_go(held(shard, 40)), Some((HEAP, ID, 40, 3)));
        assert_eq!(keep.held(), 3);
        // An entry that can no longer be told also drops it.
        let s3 = (3, 2, 1);
        let (_, found, runs) = keep.find(&a, s3, 4, |k| (k != 1).then_some([11, 0, 14][k as usize]));
        assert_eq!(found, Found::Dropped);
        assert!(runs.is_empty(), "its maker still holds it");
    }
}
