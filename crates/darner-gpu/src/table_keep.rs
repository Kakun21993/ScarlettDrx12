//! Tables of their own kept across frames (`DARNER_TABLE_KEPT=1`; off by default, and not
//! with `DARNER_SHARED_TABLES=1`).
//!
//! A table that runs past the slots the host heap mirrors (`crate::draw`'s
//! `TableGroup::needs_snapshot`) is a table of its own: made afresh in dynamic slots by
//! every list that binds it, every frame (about 9,000 a frame at standstill, 2.9 us each).
//! Here such a table, once made whole (every entry made, no constant view, no copy of the
//! list's), keeps its slots: a bind of the same records uses them, as a list uses a table
//! it made earlier itself, and brings what they show up to date for its draws.
//!
//! Kept by content, not by place: what a slot of such a table shows is decided by its
//! record's words alone (`crate::descriptor::view` reads nothing else), so a table is known
//! by its host heap, its slot count and its records, wherever the title put them (it lays
//! many down afresh every frame: a first table, keyed by place too, was found again 11
//! times a frame of 6,900 kept). Its slots left null for constant buffers read as root
//! views (`DARNER_TABLE_CBV_ROOT`) are part of its records. A key is kept only at its
//! second sight within [`SEEN_FRAMES`] frames ([`Seen`]): a table bound once costs nothing
//! more than before.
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
//! unused, after [`BUSY_IDLE_FRAMES`] when more than three quarters of [`MOST`] are held,
//! the least recently used first when more than [`MOST`] would be held, and all of a heap's
//! when it has no free slot. With no room under [`MOST`] a table is not kept (made for its
//! list as before): nothing ever waits for kept slots.

use std::collections::HashMap;
use std::sync::RwLock;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed, Ordering::SeqCst};

/// A title descriptor slot's words (tag, view, generation), or a marker of a slot left null
/// for a root view.
pub(crate) type Record = [u32; 3];

/// Title heap, host heap id, slot count, a hash of the records.
pub(crate) type Key = (usize, u64, u32, u64);

/// The counts a kept table was last found right at: `VIEW_EPOCH`, buffer copy changes,
/// [`MOVED`].
pub(crate) type Stamp = (u64, u64, u64);

/// A run of slots to give back: title heap, host heap id, first slot, count.
type Run = (usize, u64, u32, u32);

/// A list's hold on a kept table: shard, title heap, host heap id, first slot.
pub(crate) type Held = (u8, usize, u64, u32);

/// The slots kept tables hold at most: a quarter of a view heap's dynamic slots
/// (`crate::descriptor::host::DYNAMIC`); the rest stays for tables made per list.
const MOST: u64 = 65_536;

/// Frames a table no list holds is kept unused.
const IDLE_FRAMES: u64 = 120;

/// ... with more than three quarters of [`MOST`] held.
const BUSY_IDLE_FRAMES: u64 = 2;

/// A key seen once is kept when seen again within this many frames.
const SEEN_FRAMES: u64 = 2;

/// Keys seen once, at most (direct-mapped).
const SEEN_SLOTS: usize = 1 << 14;

/// Table addresses remembered for the counts (direct-mapped).
const PLACES: usize = 1 << 13;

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
    /// Its records: the hash in the key is not trusted alone.
    records: Box<[Record]>,
    /// Lists that used it and have not run.
    users: AtomicU32,
    stamp: Stamp,
    /// What each slot rested on when made ([`crate::descriptor::host::backing_of`]).
    backing: Box<[usize]>,
    last_frame: AtomicU64,
}

impl Kept {
    fn n(&self) -> u32 {
        self.backing.len() as u32
    }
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
            runs.push((key.0, key.1, kept.first, kept.n()));
            false
        });
        runs
    }
}

/// Keys seen once lately: a fingerprint and the frame, per slot.
struct Seen {
    slots: Box<[(AtomicU64, AtomicU64)]>,
}

impl Seen {
    fn new() -> Self {
        Self { slots: (0..SEEN_SLOTS).map(|_| (AtomicU64::new(0), AtomicU64::new(0))).collect() }
    }

    /// `key` is seen at `frame`: whether it was seen once before within [`SEEN_FRAMES`]
    /// frames (then forgotten), else noted. (Two keys on one slot: the later one stays.)
    fn again(&self, key: &Key, frame: u64) -> bool {
        let print = fingerprint(key);
        let (at, when) = &self.slots[(print >> 32) as usize % SEEN_SLOTS];
        if at.load(Relaxed) == print && frame.saturating_sub(when.load(Relaxed)) <= SEEN_FRAMES {
            at.store(0, Relaxed);
            return true;
        }
        at.store(print, Relaxed);
        when.store(frame, Relaxed);
        false
    }
}

fn fingerprint(key: &Key) -> u64 {
    let h = (key.3 ^ (key.0 as u64).rotate_left(17) ^ key.1.rotate_left(41) ^ u64::from(key.2))
        .wrapping_mul(0x9e37_79b9_7f4a_7c15);
    h | 1
}

/// What [`Keep::look`] decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Look {
    /// Kept: held by the caller's list now (shard, first slot).
    Kept(u8, u32),
    /// Make it to be kept ([`Keep::add`]).
    Make,
    /// Make it for the list alone, as before.
    Pass,
}

/// Counts: eligible tables, found kept, looked at again and right, dropped, first sights,
/// of them at a place of the frame before with other records, kept at a second sight, not
/// kept as not whole, not kept for want of room.
const ELIGIBLE: usize = 0;
const FOUND: usize = 1;
const CHECKED: usize = 2;
const DROPPED: usize = 3;
const FIRST: usize = 4;
const PLACE_REUSED: usize = 5;
const ADDED: usize = 6;
const NOT_WHOLE: usize = 7;
const FULL: usize = 8;

pub(crate) struct Keep {
    shards: [RwLock<Shard>; SHARDS],
    /// Slots held by live and dropped tables.
    held: AtomicU64,
    seen: Seen,
    /// Table addresses bound lately: address, frame, records hash.
    places: Box<[[AtomicU64; 3]]>,
    counts: [AtomicU64; 9],
}

fn read(shard: &RwLock<Shard>) -> std::sync::RwLockReadGuard<'_, Shard> {
    shard.read().unwrap_or_else(|e| e.into_inner())
}

fn write(shard: &RwLock<Shard>) -> std::sync::RwLockWriteGuard<'_, Shard> {
    shard.write().unwrap_or_else(|e| e.into_inner())
}

fn shard_of(key: &Key) -> usize {
    (fingerprint(key) >> 61) as usize % SHARDS
}

impl Keep {
    fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| RwLock::new(Shard::default())),
            held: AtomicU64::new(0),
            seen: Seen::new(),
            places: (0..PLACES).map(|_| [const { AtomicU64::new(0) }; 3]).collect(),
            counts: [const { AtomicU64::new(0) }; 9],
        }
    }

    fn count(&self, what: usize) {
        // (The process's own keep counts per thread while a list is translated.)
        if std::ptr::eq(self, &*KEEP) {
            crate::tally::add(&KEEP.counts[what], 1);
        } else {
            self.counts[what].fetch_add(1, Relaxed);
        }
    }

    /// The table at `table` of `key` with `records` is bound at `frame`: kept and held once
    /// more, to be made and kept, or made as before. `backing_now(k)` tells what slot `k`
    /// rests on now, asked only if the counts moved since it was last found right (`now`,
    /// read before). Also the runs to give back.
    fn look(
        &self,
        key: &Key,
        records: &[Record],
        table: u64,
        now: Stamp,
        frame: u64,
        backing_now: impl FnMut(u32) -> Option<usize>,
    ) -> (Look, Vec<Run>) {
        self.count(ELIGIBLE);
        let reused = self.place(table, frame, key.3);
        let (at, found, mut runs) = self.find(key, records, now, frame, backing_now);
        match found {
            Found::Ready(first) => {
                self.count(FOUND);
                return (Look::Kept(at, first), runs);
            }
            Found::Checked(first) => {
                self.count(FOUND);
                self.count(CHECKED);
                return (Look::Kept(at, first), runs);
            }
            Found::Other => return (Look::Pass, runs),
            // (Seen before: made again to be kept.)
            Found::Dropped => self.count(DROPPED),
            Found::Missing => {
                if !self.seen.again(key, frame) {
                    self.count(FIRST);
                    if reused {
                        self.count(PLACE_REUSED);
                    }
                    return (Look::Pass, runs);
                }
            }
        }
        if !self.room(u64::from(key.2), &mut runs) {
            self.count(FULL);
            return (Look::Pass, runs);
        }
        (Look::Make, runs)
    }

    /// Notes `table` bound at `frame` with records `hash`: whether it was bound in the frame
    /// before with other records.
    fn place(&self, table: u64, frame: u64, hash: u64) -> bool {
        let i = ((table >> 5).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 51) as usize % PLACES;
        let [at, when, was] = &self.places[i];
        let reused = at.load(Relaxed) == table && when.load(Relaxed) + 1 == frame && was.load(Relaxed) != hash;
        at.store(table, Relaxed);
        when.store(frame, Relaxed);
        was.store(hash, Relaxed);
        reused
    }

    /// Whether `n` more slots fit under [`MOST`], once the least recently used tables no list
    /// holds are taken out if needed (their runs onto `runs`).
    fn room(&self, n: u64, runs: &mut Vec<Run>) -> bool {
        if self.held.load(Relaxed) + n <= MOST {
            return true;
        }
        runs.extend(self.least_used(n));
        self.held.load(Relaxed) + n <= MOST
    }

    fn find(
        &self,
        key: &Key,
        records: &[Record],
        now: Stamp,
        frame: u64,
        mut backing_now: impl FnMut(u32) -> Option<usize>,
    ) -> (u8, Found, Vec<Run>) {
        let at = shard_of(key);
        let shard = &self.shards[at];
        let (first, backing) = {
            let s = read(shard);
            let Some(kept) = s.live.get(key) else {
                return (at as u8, Found::Missing, Vec::new());
            };
            if *kept.records != *records {
                return (at as u8, Found::Other, Vec::new());
            }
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
        let n = kept.n();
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

    /// The table of `key` with `records`, made at `first` from the counts `at` (read before
    /// it was made), its slots resting on `backing`, is kept, held once by its list: its
    /// shard. `None` (the list keeps the slots as its own): another list kept it first, or
    /// no room. Also the runs to give back.
    fn add(&self, key: Key, records: &[Record], first: u32, at: Stamp, backing: Box<[usize]>, frame: u64) -> (Option<u8>, Vec<Run>) {
        let n = u64::from(key.2);
        let mut runs = Vec::new();
        if !self.room(n, &mut runs) {
            self.count(FULL);
            return (None, runs);
        }
        let i = shard_of(&key);
        let mut s = write(&self.shards[i]);
        if s.live.contains_key(&key) {
            return (None, runs);
        }
        s.by_first.insert((key.0, key.1, first), key);
        s.live.insert(
            key,
            Kept {
                first,
                records: records.into(),
                users: AtomicU32::new(1),
                stamp: at,
                backing,
                last_frame: AtomicU64::new(frame),
            },
        );
        self.held.fetch_add(n, Relaxed);
        self.count(ADDED);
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

    /// Once a frame: the tables no list holds that were unused for [`IDLE_FRAMES`] frames,
    /// or for [`BUSY_IDLE_FRAMES`] with more than three quarters of [`MOST`] held.
    fn sweep(&self, frame: u64) -> Vec<Run> {
        let idle = if self.held.load(Relaxed) > MOST / 4 * 3 { BUSY_IDLE_FRAMES } else { IDLE_FRAMES };
        self.evict(|_, kept| frame.saturating_sub(kept.last_frame.load(Relaxed)) > idle)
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

/// What [`Keep::find`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Found {
    /// Kept, the counts as they were: its first slot.
    Ready(u32),
    /// Kept, looked at again and right: its first slot.
    Checked(u32),
    /// Kept, but no longer right: dropped.
    Dropped,
    /// Another table with the key's hash is kept.
    Other,
    Missing,
}

static KEEP: std::sync::LazyLock<Keep> = std::sync::LazyLock::new(Keep::new);

/// The frame tables were last let go unused at.
static SWEPT: AtomicU64 = AtomicU64::new(0);

/// Gives `runs` back, as a list's dynamic slots go back once it has run.
fn give_back(runs: &[Run]) {
    crate::descriptor::release_dynamic_batch(runs, true);
}

/// The table at `table` of `key` with `records` is bound: [`Look::Kept`] (held by the
/// caller's list until [`let_go`]), [`Look::Make`] or [`Look::Pass`]. `view_at(k)`: the
/// view slot `k` names now (`None`: none, or a slot left null for a root view).
pub(crate) fn look(
    key: &Key,
    records: &[Record],
    table: u64,
    mut view_at: impl FnMut(u32) -> Option<crate::descriptor::View>,
) -> Look {
    let now = stamp();
    let (look, runs) = KEEP.look(key, records, table, now, crate::frame::current(), |k| match view_at(k) {
        Some(view) => crate::descriptor::host::backing_of(&view),
        None => Some(0),
    });
    give_back(&runs);
    look
}

/// The table of `key` with `records`, made in dynamic slots from `first` on from the counts
/// `at` (read before it was made), with its slots resting on `backing`, is kept, held once
/// by the caller's list until [`let_go`]: its shard. `None`: the list keeps the slots as
/// its own.
pub(crate) fn add(key: Key, records: &[Record], first: u32, at: Stamp, backing: Box<[usize]>) -> Option<u8> {
    let (kept, runs) = KEEP.add(key, records, first, at, backing, crate::frame::current());
    give_back(&runs);
    kept
}

/// A table [`look`] said to make was not whole (an entry not made, or told otherwise after
/// it was made than before, a constant view, a copy of the list's): not kept.
pub(crate) fn not_whole() {
    KEEP.count(NOT_WHOLE);
}

/// The caller's list has run, or is reset or let go: its holds on kept tables end. Once
/// a frame, the tables no list held for long go back ([`Keep::sweep`]).
pub(crate) fn let_go(held: &mut Vec<Held>) {
    let mut runs: Vec<Run> = held.drain(..).filter_map(|h| KEEP.let_go(h)).collect();
    let frame = crate::frame::current();
    let swept = SWEPT.load(Relaxed);
    if swept != frame && SWEPT.compare_exchange(swept, frame, Relaxed, Relaxed).is_ok() {
        runs.extend(KEEP.sweep(frame));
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
    let c = KEEP.counts.each_ref().map(|a| a.swap(0, Relaxed) as f64 / frames.max(1.0));
    format!(
        "; kept (DARNER_TABLE_KEPT): {:.0} eligible, {:.0} found kept ({:.0} looked at again), {:.0} dropped, {:.0} first sights ({:.0} at a place of the frame before with other records), {:.0} kept at a second sight, not kept {:.0} as not whole and {:.0} for want of room, {} slots held",
        c[ELIGIBLE],
        c[FOUND],
        c[CHECKED],
        c[DROPPED],
        c[FIRST],
        c[PLACE_REUSED],
        c[ADDED],
        c[NOT_WHOLE],
        c[FULL],
        KEEP.held()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAP: usize = 0x1000;
    const ID: u64 = 7;
    const S: Stamp = (1, 1, 1);

    fn records(seed: u32, n: u32) -> Vec<Record> {
        (0..n).map(|k| [0x7a, seed + k, 1]).collect()
    }

    fn key(seed: u32, n: u32) -> Key {
        (HEAP, ID, n, u64::from(seed).wrapping_mul(0x1234_5678_9abc_def1))
    }

    fn held(shard: u8, first: u32) -> Held {
        (shard, HEAP, ID, first)
    }

    fn look(keep: &Keep, seed: u32, n: u32, table: u64, frame: u64) -> Look {
        keep.look(&key(seed, n), &records(seed, n), table, S, frame, |_| Some(0)).0
    }

    fn make(keep: &Keep, seed: u32, n: u32, first: u32, frame: u64) -> u8 {
        keep.add(key(seed, n), &records(seed, n), first, S, vec![0; n as usize].into(), frame).0.expect("kept")
    }

    /// A key is made to be kept only at its second sight within the frames allowed; a
    /// first sight holds nothing.
    #[test]
    fn kept_at_second_sight() {
        let keep = Keep::new();
        assert_eq!(look(&keep, 1, 4, 0x100, 10), Look::Pass);
        assert_eq!(keep.held(), 0);
        assert_eq!(look(&keep, 1, 4, 0x100, 11), Look::Make);
        // Seen once, then not again for too long: a first sight again.
        assert_eq!(look(&keep, 2, 4, 0x200, 10), Look::Pass);
        assert_eq!(look(&keep, 2, 4, 0x200, 10 + SEEN_FRAMES + 1), Look::Pass);
        assert_eq!(look(&keep, 2, 4, 0x200, 10 + SEEN_FRAMES + 2), Look::Make);
        assert_eq!(keep.counts[FIRST].load(Relaxed), 3);
    }

    /// Kept by content: the same records at another address find the kept table; other
    /// records with the same hash do not.
    #[test]
    fn content_key_ignores_the_place() {
        let keep = Keep::new();
        let shard = make(&keep, 5, 3, 40, 1);
        assert_eq!(look(&keep, 5, 3, 0x9000, 2), Look::Kept(shard, 40));
        assert_eq!(look(&keep, 5, 3, 0xa000, 3), Look::Kept(shard, 40));
        let mut other = records(5, 3);
        other[2][1] ^= 1;
        assert_eq!(keep.look(&key(5, 3), &other, 0x9000, S, 3, |_| Some(0)).0, Look::Pass);
        // A place of the frame before with other records is told.
        assert_eq!(look(&keep, 6, 3, 0xa000, 4), Look::Pass);
        assert_eq!(keep.counts[PLACE_REUSED].load(Relaxed), 1);
    }

    /// With every slot under the cap held by lists, a table is not kept and nothing waits;
    /// once let go, the least recently used make room.
    #[test]
    fn full_cap_falls_back() {
        let keep = Keep::new();
        let half = (MOST / 2) as u32;
        let a = make(&keep, 10, half, 0, 1);
        let b = make(&keep, 20, half, half, 2);
        assert_eq!(look(&keep, 30, 8, 0x100, 3), Look::Pass);
        assert_eq!(look(&keep, 30, 8, 0x100, 3), Look::Pass, "second sight, but no room");
        assert_eq!(keep.counts[FULL].load(Relaxed), 1);
        assert_eq!(keep.add(key(30, 8), &records(30, 8), MOST as u32, S, vec![0; 8].into(), 3).0, None);
        assert_eq!(keep.let_go(held(a, 0)), None);
        assert_eq!(keep.let_go(held(b, half)), None);
        let (kept, runs) = keep.add(key(30, 8), &records(30, 8), MOST as u32, S, vec![0; 8].into(), 4);
        assert!(kept.is_some());
        assert_eq!(runs, vec![(HEAP, ID, 0, half)], "the least recently used went");
    }

    /// Unused tables go after the idle frames, sooner when most of the cap is held; held
    /// ones never.
    #[test]
    fn sweep_by_age_and_load() {
        let keep = Keep::new();
        let a = make(&keep, 1, 16, 0, 1);
        assert!(keep.sweep(1 + IDLE_FRAMES + 1).is_empty(), "held");
        assert_eq!(keep.let_go(held(a, 0)), None);
        assert!(keep.sweep(1 + IDLE_FRAMES).is_empty());
        assert_eq!(keep.sweep(2 + IDLE_FRAMES), vec![(HEAP, ID, 0, 16)]);
        let big = (MOST / 4 * 3) as u32;
        let b = make(&keep, 2, big + 1, 100, 10);
        assert_eq!(keep.let_go(held(b, 100)), None);
        assert!(keep.sweep(10 + BUSY_IDLE_FRAMES).is_empty());
        assert_eq!(keep.sweep(11 + BUSY_IDLE_FRAMES).len(), 1);
        assert_eq!(keep.held(), 0);
    }

    /// The counts moved: slots resting on the same as when made, the table is used and noted
    /// at the new counts; one changed, it is dropped, its slots back once its last list has
    /// run, and made again at once.
    #[test]
    fn moved_counts_look_again() {
        let keep = Keep::new();
        let k = key(7, 3);
        let r = records(7, 3);
        let shard = keep.add(k, &r, 40, S, vec![11, 0, 13].into(), 1).0.unwrap();
        let s1 = (2, 1, 1);
        let mut asked = 0;
        let backing = [11, 0, 13];
        let found = keep.look(&k, &r, 0x700, s1, 2, |i| {
            asked += 1;
            Some(backing[i as usize])
        });
        assert_eq!(found.0, Look::Kept(shard, 40));
        assert_eq!(asked, 3);
        assert_eq!(keep.look(&k, &r, 0x700, s1, 2, |_| panic!("asked")).0, Look::Kept(shard, 40));
        let s2 = (2, 2, 1);
        let (found, runs) = keep.look(&k, &r, 0x700, s2, 3, |i| Some(if i == 2 { 14 } else { backing[i as usize] }));
        assert_eq!(found, Look::Make);
        assert!(runs.is_empty(), "held by lists");
        assert!(keep.add(k, &r, 80, s2, vec![11, 0, 14].into(), 3).0.is_some());
        assert_eq!(keep.let_go(held(shard, 40)), None);
        assert_eq!(keep.let_go(held(shard, 40)), None);
        assert_eq!(keep.let_go(held(shard, 40)), Some((HEAP, ID, 40, 3)));
        assert_eq!(keep.held(), 3);
    }
}
