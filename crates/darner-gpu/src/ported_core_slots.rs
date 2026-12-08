//! `DARNER_PORTED_CORE_SLOTS=1` (off by default): the port source's descriptor
//! model, per-draw lists of view slots and views made once per record, brought
//! in piece by piece. The pieces here, in the order they must come:
//!
//! 1. **When a record's view is another** (this file). In the port source a
//!    view a draw's list names is made once for its record and stands until
//!    one of a few events, each told when it happens (`descriptor::stage`,
//!    module comment): the title releases the resource (the record's
//!    generation moves), the host copy found for a buffer view's memory is
//!    another (`stage::changed`), and the texture a placed view shows is
//!    made, replaced or removed at the title's texture events
//!    (`crate::texevents`). Nothing is checked at a use.
//!
//!    Darner's textures change on the host side at events of its own that
//!    the title never sees: a texture view's slot shows a neutral texture
//!    while the texture's first upload runs and is made again when it has run
//!    ("flipped", `descriptor::host` `texture_slots_flip`); a texture let go
//!    for room shows nothing or its tiny copy (slot eviction, texture
//!    residency); a host copy is made again with other levels, or moved
//!    whole. A view made once and kept would go on showing the neutral
//!    texture, or a texture let go, for good. So each of those is told here,
//!    by the record it is a view of, and by the title resource whose host
//!    copy was made ([`record_changed`], [`resource_changed`]), and the
//!    address events the port source tells its staged views are kept too
//!    ([`range_changed`], [`range_left`]). A view kept for a record stands
//!    while [`epoch`] of its record and [`resource_epoch`] of its resource
//!    are what they were when its making began.
//!
//!    Where the slot events come from: every change of what a host slot of a
//!    title slot shows goes through one place (`HostHeap::keep`), which tells
//!    [`Told::kept`] the record the slot shows then. A slot that shows the
//!    same record with another host resource (a flip, a copy made again, a
//!    tiny copy put in or taken out) and a slot that stops showing a record
//!    without the title writing another there (made null or neutral) are
//!    the record's events. A slot that goes from one record to another is
//!    the title's write and no event of either: the record written has its
//!    view made when it is first named, the other is untouched.
//!
//! 2. The lists of view slots a draw's tables are read through
//!    ([`lists`]): built once per table fill, carried from the fill before at
//!    the same root slot entry by entry where the record's bytes are the same,
//!    taken again when a kept view's slot moved ([`moved`]).
//!
//! With the switch off nothing here keeps anything: [`Told`] has no slots,
//! the calls return at once, and the logs stay empty.

pub(crate) mod lists;


use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed, Ordering::SeqCst};

/// Whether the switch is set (`DARNER_PORTED_CORE_SLOTS=1`), read once.
pub(crate) fn asked() -> bool {
    static ASKED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ASKED.get_or_init(|| std::env::var_os("DARNER_PORTED_CORE_SLOTS").is_some_and(|v| v == "1"))
}

/// [`asked`], said once.
pub(crate) fn on() -> bool {
    if !asked() {
        return false;
    }
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| {
        tracing::info!(
            "descriptor slots: texture views' host-side changes told per record (flips, neutral and evicted slots, \
             host copies made again), for views made once per record and per-draw lists of view slots \
             (DARNER_PORTED_CORE_SLOTS=1)"
        );
    });
    true
}

/// Counts since the last line: record events, resource events, address
/// changes, address ends; slot changes looked at.
static COUNTS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
const RECORDS: usize = 0;
const RESOURCES: usize = 1;
const RANGES: usize = 2;
const LEFT: usize = 3;
const LOOKED: usize = 4;

/// Every event told, counted: while it is the same, every view kept since
/// stands (the port source's `stage::moved`, which a draw's list reads before
/// it loads any record's slot and walks again when it moved).
static MOVED: AtomicU64 = AtomicU64::new(0);

/// [`MOVED`], read before the epochs it is to stand for.
pub(crate) fn moved() -> u64 {
    MOVED.load(SeqCst)
}

/// The count every event is stamped with ([`Epochs`]).
static SEQ: AtomicU64 = AtomicU64::new(0);

fn stamp() -> u64 {
    let seq = SEQ.fetch_add(1, SeqCst) + 1;
    MOVED.fetch_add(1, SeqCst);
    seq
}

/// The last event of each key told, as the stamp it was told at, in
/// [`SHARDS`] maps. A map that holds [`SHARD_MOST`] keys is emptied, and
/// every key of it answers the stamp of the emptying from then on (`floor`):
/// a view kept from before finds its key moved, as it would at an event of
/// its own. So the maps stay bounded however many records and textures the
/// title goes through.
struct Epochs {
    shards: [Mutex<Shard>; SHARDS],
}

#[derive(Default)]
struct Shard {
    floor: u64,
    last: HashMap<u64, u64, std::hash::BuildHasherDefault<KeyHasher>>,
}

const SHARDS: usize = 64;
const SHARD_MOST: usize = 1 << 14;

impl Epochs {
    const fn new() -> Self {
        Epochs {
            shards: [const { Mutex::new(Shard { floor: 0, last: HashMap::with_hasher(std::hash::BuildHasherDefault::new()) }) }; SHARDS],
        }
    }

    fn shard(&self, key: u64) -> &Mutex<Shard> {
        use std::hash::Hasher;
        let mut h = KeyHasher::default();
        h.write_u64(key);
        &self.shards[(h.finish() >> 40) as usize % SHARDS]
    }

    /// `key` is another from `seq` on.
    fn told(&self, key: u64, seq: u64) {
        let mut shard = self.shard(key).lock().unwrap_or_else(|e| e.into_inner());
        if shard.last.len() >= SHARD_MOST && !shard.last.contains_key(&key) {
            shard.last.clear();
            shard.floor = seq;
        }
        shard.last.insert(key, seq);
    }

    /// The stamp of `key`'s last event (0: none, since the start).
    fn of(&self, key: u64) -> u64 {
        let shard = self.shard(key).lock().unwrap_or_else(|e| e.into_inner());
        shard.last.get(&key).copied().unwrap_or(0).max(shard.floor)
    }
}

static RECORD_EPOCHS: Epochs = Epochs::new();
static RESOURCE_EPOCHS: Epochs = Epochs::new();

/// The host side of the record with key `key` (`generation << 32 | i`, as
/// a host heap's slot keeps it) is another from now on: its view kept, if
/// any, is made again at its next use.
pub(crate) fn record_changed(key: u64) {
    if key == 0 || !on() {
        return;
    }
    RECORD_EPOCHS.told(key, stamp());
    COUNTS[RECORDS].fetch_add(1, Relaxed);
}

/// Title texture `resource` has a host copy made now (its first, or one
/// made again: other levels, moved, shared): the views of it kept are made
/// again at their next use (`crate::descriptor::texture_made`).
pub(crate) fn resource_changed(resource: usize) {
    if resource == 0 || !on() {
        return;
    }
    RESOURCE_EPOCHS.told(resource as u64, stamp());
    COUNTS[RESOURCES].fetch_add(1, Relaxed);
}

/// The stamp of record `key`'s last event: a view of it whose making began
/// when this was the answer stands while it still is.
pub(crate) fn epoch(key: u64) -> u64 {
    RECORD_EPOCHS.of(key)
}

/// The same of title resource `resource` ([`resource_changed`]).
pub(crate) fn resource_epoch(resource: usize) -> u64 {
    RESOURCE_EPOCHS.of(resource as u64)
}

/// What a title slot's host slot showed when last told ([`Told::kept`]),
/// per title slot of a view heap; none with the switch off.
pub(crate) struct Told(Box<[AtomicU64]>);

impl Told {
    /// For a heap of `count` title slots (0 for a sampler heap).
    pub(crate) fn new(count: u32) -> Self {
        Told(if asked() { (0..count).map(|_| AtomicU64::new(0)).collect() } else { Box::new([]) })
    }

    /// Title slot `index`'s host slot shows another host resource from now
    /// on, while the slot's record key is `key` (0: none, a null or neutral
    /// view). Called under the slot's lock, only when what it shows changed.
    pub(crate) fn kept(&self, index: u32, key: u64) {
        let Some(told) = self.0.get(index as usize) else { return };
        COUNTS[LOOKED].fetch_add(1, Relaxed);
        if let Some(changed) = transition(told.swap(key, Relaxed), key) {
            record_changed(changed);
        }
    }
}

/// The record whose host side a slot's change is an event of, if any: the
/// slot showed `before` and shows `now` with another host resource. The same
/// record again: it is shown with another resource. None now after a record:
/// that record is shown no more there without a write of the title's. One
/// record after another (or after none): the title's write, no event.
fn transition(before: u64, now: u64) -> Option<u64> {
    if now != 0 && before == now {
        Some(now)
    } else if now == 0 && before != 0 {
        Some(before)
    } else {
        None
    }
}

/// Address events as the port source's staged views hear them
/// (`stage::changed`, `stage::left`): a count, and the last [`LOG`] of them
/// as (count after it, start, end).
static RANGE_SEQ: AtomicU64 = AtomicU64::new(0);
static RANGE_LOG: Mutex<VecDeque<(u64, u64, u64)>> = Mutex::new(VecDeque::new());
const LOG: usize = 1 << 14;

/// The host copy, or the texture, that answers for title memory
/// `[start, end)` may be another from now on (`descriptor::stage::changed`).
pub(crate) fn range_changed(start: u64, end: u64) {
    if end <= start || !on() {
        return;
    }
    log_range(start, end);
    COUNTS[RANGES].fetch_add(1, Relaxed);
}

/// What lay in `[start, end)` lies there no more (`descriptor::stage::left`):
/// a view kept of memory that begins there is made again at its next use.
pub(crate) fn range_left(start: u64, end: u64) {
    if end <= start || !on() {
        return;
    }
    log_range(start, end);
    COUNTS[LEFT].fetch_add(1, Relaxed);
}

fn log_range(start: u64, end: u64) {
    let mut log = RANGE_LOG.lock().unwrap_or_else(|e| e.into_inner());
    // Under the lock: the log's counts are in order.
    let seq = RANGE_SEQ.fetch_add(1, SeqCst) + 1;
    MOVED.fetch_add(1, SeqCst);
    if log.len() == LOG {
        log.pop_front();
    }
    log.push_back((seq, start, end));
}

/// The count of address events told: what a making found while it was this
/// count stands while no later event meets its memory ([`met_since`]).
pub(crate) fn range_seq() -> u64 {
    RANGE_SEQ.load(SeqCst)
}

/// Whether an address event told after count `stamp` met `[start, end)`;
/// true too if the log no longer has them all.
pub(crate) fn met_since(stamp: u64, (start, end): (u64, u64)) -> bool {
    let log = RANGE_LOG.lock().unwrap_or_else(|e| e.into_inner());
    met_in(&log, stamp, (start, end))
}

fn met_in(log: &VecDeque<(u64, u64, u64)>, stamp: u64, (start, end): (u64, u64)) -> bool {
    let now = log.back().map_or(0, |c| c.0);
    if now <= stamp {
        return false;
    }
    log.front().is_none_or(|c| c.0 > stamp + 1) || log.iter().rev().take_while(|c| c.0 > stamp).any(|c| c.1 < end && start < c.2)
}

/// One line with the 5-second report, while the switch is on.
pub(crate) fn line(frames: f64) {
    if !asked() {
        return;
    }
    let [records, resources, ranges, left, looked] = [RECORDS, RESOURCES, RANGES, LEFT, LOOKED].map(|i| COUNTS[i].swap(0, Relaxed));
    let per = |n: u64| n as f64 / frames.max(1.0);
    tracing::info!(
        "descriptor slots (DARNER_PORTED_CORE_SLOTS=1) per frame: {:.1} records' host side changed (of {:.1} slot \
         changes), {:.1} host copies made, {:.1} address changes, {:.1} address ends",
        per(records),
        per(looked),
        per(resources),
        per(ranges),
        per(left),
    );
}

/// Mixes the 64-bit keys of the maps here (as `descriptor::stage`'s).
#[derive(Default)]
pub(crate) struct KeyHasher(u64);

impl std::hash::Hasher for KeyHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u64(u64::from(b));
        }
    }
    fn write_u64(&mut self, x: u64) {
        let h = (self.0 ^ x ^ (x >> 32)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        self.0 = h ^ (h >> 29);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slot_change_is_its_records_event_only_when_the_record_stays_or_leaves() {
        const A: u64 = 7 << 32 | 3;
        const B: u64 = 9 << 32 | 4;
        // The same record with another resource: a flip, a copy made again.
        assert_eq!(transition(A, A), Some(A));
        // Made null or neutral: the record shown before.
        assert_eq!(transition(A, 0), Some(A));
        // The title wrote another record there, or the first one.
        assert_eq!(transition(A, B), None);
        assert_eq!(transition(0, A), None);
        assert_eq!(transition(0, 0), None);
    }

    #[test]
    fn epochs_move_at_events_and_at_an_emptied_map() {
        let e = Epochs::new();
        assert_eq!(e.of(5), 0);
        e.told(5, 10);
        assert_eq!(e.of(5), 10);
        assert_eq!(e.of(6), 0, "another key is untouched");
        e.told(5, 12);
        assert_eq!(e.of(5), 12);
        // Fill one shard past its most: its keys answer the emptying's stamp.
        let shard = |k: u64| std::ptr::from_ref(e.shard(k));
        let same: Vec<u64> = (1000..).filter(|&k| shard(k) == shard(5)).take(SHARD_MOST).collect();
        for (n, &k) in same.iter().enumerate() {
            e.told(k, 100 + n as u64);
        }
        let floor = e.shard(5).lock().unwrap().floor;
        assert!(floor > 12, "the shard was emptied once");
        assert!(e.of(5) >= floor, "a key told before the emptying moved");
        assert_ne!(e.of(5), 12);
    }

    #[test]
    fn told_with_the_switch_off_keeps_nothing() {
        if std::env::var_os("DARNER_PORTED_CORE_SLOTS").is_none() {
            let told = Told::new(16);
            assert!(told.0.is_empty());
            told.kept(3, 1 << 32 | 1);
            let moved = moved();
            record_changed(1 << 32 | 1);
            resource_changed(0x1000);
            range_changed(0, 16);
            range_left(0, 16);
            assert_eq!(moved, super::moved(), "nothing is told with the switch off");
        }
    }

    #[test]
    fn the_range_log_says_what_met_a_range_since_a_count() {
        let mut log = VecDeque::new();
        assert!(!met_in(&log, 0, (0, 16)), "nothing told");
        log.push_back((1, 0x100, 0x200));
        log.push_back((2, 0x400, 0x500));
        assert!(met_in(&log, 0, (0x180, 0x190)));
        assert!(!met_in(&log, 0, (0x200, 0x400)), "between the two");
        assert!(!met_in(&log, 1, (0x100, 0x200)), "told at or before the stamp");
        assert!(met_in(&log, 1, (0x4ff, 0x600)));
        assert!(!met_in(&log, 2, (0, u64::MAX)), "nothing after the last");
        // The log lost what came after the stamp: everything met.
        log.pop_front();
        assert!(met_in(&log, 0, (0x900, 0x901)));
    }
}
