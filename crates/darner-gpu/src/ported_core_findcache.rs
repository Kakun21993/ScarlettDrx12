//! `DARNER_PORTED_CORE_FINDCACHE=1`: the port source's way of finding a
//! title buffer's host copy again, and of a list holding the copies and
//! buffer objects it uses. Off by default.
//!
//! Three parts:
//!
//! - Kept answers ([`Answers`]): a thread keeps what the table of title
//!   buffers (`crate::shadow`'s `BUFFERS`) answered, with the copy counted on
//!   that thread alone (an `Rc` over the copy), for the span of asks the
//!   same buffer answers while the table is as it was (the port source's
//!   `Kept` and `holding_span`). An ask a kept answer meets takes no lock and
//!   writes nothing another thread reads. Without it the layer's own answers
//!   ([`crate::shadow`]'s `FOUND`) held the copy weakly, so each one given
//!   counted on the copy itself (`Weak::upgrade`, one line of memory every
//!   recording thread writes), and a buffer object's answer was not kept at
//!   all: every such ask took the table's lock and walked it. A buffer
//!   object's uploaded copy is answered only while the object is in its
//!   class, checked at the ask, as the table checks it. Every change of the
//!   table ends every kept answer, as in the port source: the next ask of
//!   the thread that meets none lets the ended ones go, with their copies.
//!
//! - A list holds a copy once however often it is asked ([`ListHeld::hold_copy`],
//!   the port source's `HostList::hold_copy` with its `held_lately`): before,
//!   each refresh of such a copy pushed a counted clone in a box onto the
//!   list.
//!
//! - A list's uses of buffer objects under an open write lock are noted in
//!   the list itself ([`ListHeld::note_open_use`], the port source's
//!   `HostList::note_open_use`): before, every list's notes were in one table
//!   behind one lock, walked twice per note.
//!
//! (The windows outside buffers: with the switch an ask that finds its
//! window there already does not check the window's reach against the taken
//! buffers again; the port source checks it where it makes the window. That
//! check only reports; the answer is the same.)

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// The switch, read once: 0 off; 1 the lists' parts (copies held once,
/// open uses per list) and the window check; 2 (`kept` or `2`) those and
/// the kept answers.
fn mode() -> u8 {
    static MODE: OnceLock<u8> = OnceLock::new();
    *MODE.get_or_init(|| {
        let v = std::env::var("DARNER_PORTED_CORE_FINDCACHE").unwrap_or_default();
        let mode = match v.trim() {
            "1" => 1,
            "2" | "kept" => 2,
            _ => 0,
        };
        match mode {
            1 => tracing::info!(
                "title buffers' copies held once per list, open uses noted per list; no kept answers                  (DARNER_PORTED_CORE_FINDCACHE=1; =kept adds them)"
            ),
            2 => tracing::info!(
                "title buffers' copies found by answers each thread keeps, held once per list, open uses noted per list                  (DARNER_PORTED_CORE_FINDCACHE=kept)"
            ),
            _ => {}
        }
        mode
    })
}

/// Whether `DARNER_PORTED_CORE_FINDCACHE` is on (`1` or `kept`).
pub(crate) fn on() -> bool {
    mode() != 0
}

/// Whether the kept answers are on (`DARNER_PORTED_CORE_FINDCACHE=kept`).
pub(crate) fn kept_on() -> bool {
    mode() == 2
}

/// What decides whether a kept answer still stands beside the table's
/// count: a buffer object whose uploaded copy is the answer only while it
/// is in its class.
pub(crate) trait Stands {
    fn stands(&self) -> bool;
}

impl Stands for crate::bufobj::Object {
    fn stands(&self) -> bool {
        self.in_class()
    }
}

/// An answer a thread keeps: while the table is as it was (`opened`), every
/// ask `[address, end)` with `from <= address < until` and `end <=
/// self.end` finds the same buffer, whose copy is `copy`.
///
/// Why the span answers alike ([`span`]): the buffer that holds an ask is
/// the last, in the table's order, of the buffers that start at or below the
/// ask's address and end at or past its end. From `from` to `until` the
/// buffers that start at or below the address are the same ones in the same
/// order, and those after the holder end at or below `from`, so they hold no
/// ask that begins there.
pub(crate) struct Answer<C, O> {
    from: u64,
    until: u64,
    end: u64,
    copy: Rc<C>,
    /// The buffer object whose uploaded copy `copy` is: the answer stands
    /// only while it is in its class.
    object: Option<Arc<O>>,
}

impl<C, O: Stands> Answer<C, O> {
    fn meets(&self, address: u64, end: u64) -> bool {
        self.from <= address && address < self.until && end <= self.end && self.object.as_ref().is_none_or(|o| o.stands())
    }
}

/// Places of the answers a thread keeps by a hash of the ask (the layer's
/// `FOUND` had as many).
const PLACES: usize = 1024;

/// Answers a thread keeps of its latest, whatever they hash to (the port
/// source keeps these alone).
const LATEST: usize = 4;

/// The answers one thread keeps, all given while the table's count was
/// `opened`.
pub(crate) struct Answers<C, O> {
    opened: u64,
    places: Vec<Option<Rc<Answer<C, O>>>>,
    /// The places filled, so that letting them go walks only those.
    filled: Vec<u16>,
    latest: [Option<Rc<Answer<C, O>>>; LATEST],
    next: usize,
}

impl<C, O> Default for Answers<C, O> {
    fn default() -> Self {
        Self {
            opened: 0,
            places: Vec::new(),
            filled: Vec::new(),
            latest: Default::default(),
            next: 0,
        }
    }
}

/// What the answers let go: dropped by the caller once it no longer
/// borrows the answers (a copy's drop does work of its own).
pub(crate) type Gone<C, O> = Vec<Rc<Answer<C, O>>>;

fn place(address: u64, end: u64) -> usize {
    let h = (address ^ end.rotate_left(32)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    (h >> 54) as usize % PLACES
}

impl<C, O: Stands> Answers<C, O> {
    /// The copy a kept answer gives for `[address, end)` while the table's
    /// count is `opened`. With the count moved on, every answer has ended:
    /// they go into `gone`, with their copies.
    pub(crate) fn ask(&mut self, address: u64, end: u64, opened: u64, gone: &mut Gone<C, O>) -> Option<Rc<C>> {
        if opened != self.opened {
            self.let_go(gone);
            self.opened = opened;
            return None;
        }
        if let Some(Some(a)) = self.places.get(place(address, end))
            && a.meets(address, end)
        {
            return Some(a.copy.clone());
        }
        self.latest.iter().flatten().find(|a| a.meets(address, end)).map(|a| a.copy.clone())
    }

    /// Keeps an answer the table gave at count `opened`: the copy `copy` of
    /// the buffer ending at `holder_end`, for asks from `from` to `until`;
    /// asked as `[address, end)`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn keep(
        &mut self,
        opened: u64,
        address: u64,
        end: u64,
        (from, until): (u64, u64),
        holder_end: u64,
        copy: &C,
        object: Option<&Arc<O>>,
        gone: &mut Gone<C, O>,
    ) where
        C: Clone,
    {
        if opened != self.opened {
            self.let_go(gone);
            self.opened = opened;
        }
        if self.places.is_empty() {
            self.places.resize_with(PLACES, || None);
        }
        let answer = Rc::new(Answer {
            from,
            until,
            end: holder_end,
            copy: Rc::new(copy.clone()),
            object: object.cloned(),
        });
        let at = place(address, end);
        match self.places[at].replace(answer.clone()) {
            Some(old) => gone.push(old),
            None => self.filled.push(at as u16),
        }
        self.next %= LATEST;
        if let Some(old) = self.latest[self.next].replace(answer) {
            gone.push(old);
        }
        self.next += 1;
    }

    fn let_go(&mut self, gone: &mut Gone<C, O>) {
        for at in self.filled.drain(..) {
            if let Some(a) = self.places[at as usize].take() {
                gone.push(a);
            }
        }
        gone.extend(self.latest.iter_mut().filter_map(Option::take));
    }

    #[cfg(test)]
    fn kept(&self) -> usize {
        self.filled.len() + self.latest.iter().flatten().count()
    }
}

/// The span of addresses whose asks ending at or below the holder's end
/// find the holder `holder` while the table is as it is ([`Answer`]), for
/// an ask at `address`: `at_or_below` are the table's buffers (start,
/// resource, end) that start at or below `address`, from the last in the
/// table's order down; `next_start` is the start of the first buffer above
/// `address`. From the start of the first of them, or the furthest end of
/// the buffers passed over before the holder if that is higher, up to
/// `next_start`. `None` if the holder is not among the first 64 (the port
/// source's walk goes no further; the answer is then not kept), and `None`
/// if a buffer passed over reaches past `address` (the span would not hold
/// the ask itself: nothing to keep).
pub(crate) fn span(
    address: u64,
    at_or_below: impl Iterator<Item = ((u64, usize), u64)>,
    next_start: Option<u64>,
    holder: (u64, usize),
) -> Option<(u64, u64)> {
    let mut from = None;
    let mut passed = 0;
    for (key, end) in at_or_below.take(64) {
        let from = *from.get_or_insert(key.0);
        if key == holder {
            let from = from.max(passed);
            return (from <= address).then(|| (from, next_start.unwrap_or(u64::MAX)));
        }
        passed = passed.max(end);
    }
    None
}

thread_local! {
    /// This thread's kept answers ([`Answers`]).
    static KEPT: RefCell<Answers<Arc<crate::shadow::Shadow>, crate::bufobj::Object>> = RefCell::new(Answers::default());
    /// Answers [`keep`] let go, under the table's read lock: their copies
    /// are dropped at the thread's next [`kept`], with no lock of ours held
    /// (a copy's drop may be the last, and does work of its own).
    static LATER: RefCell<Gone<Arc<crate::shadow::Shadow>, crate::bufobj::Object>> = const { RefCell::new(Vec::new()) };
    /// This thread's counts not yet added to [`COUNTS`].
    static MINE: std::cell::Cell<[u64; COUNTED]> = const { std::cell::Cell::new([0; COUNTED]) };
}

/// The copy one of the calling thread's kept answers gives for `[address,
/// end)` while the table's count is `opened` (`crate::shadow::changes`).
/// Called with no lock of the table held.
pub(crate) fn kept(address: u64, end: u64, opened: u64) -> Option<Rc<Arc<crate::shadow::Shadow>>> {
    let mut gone = LATER.with_borrow_mut(std::mem::take);
    let had = gone.len();
    let copy = KEPT.with_borrow_mut(|k| k.ask(address, end, opened, &mut gone));
    let let_go = (gone.len() - had) as u64;
    drop(gone);
    count(if copy.is_some() { HITS } else { MISSES }, 1);
    if let_go > 0 {
        count(LET_GO, let_go);
    }
    copy
}

/// The calling thread keeps an answer the table gave under its read lock
/// at count `opened` ([`Answers::keep`]). What it lets go is dropped later
/// ([`LATER`]).
#[allow(clippy::too_many_arguments)]
pub(crate) fn keep(
    opened: u64,
    address: u64,
    end: u64,
    span: (u64, u64),
    holder_end: u64,
    copy: &Arc<crate::shadow::Shadow>,
    object: Option<&Arc<crate::bufobj::Object>>,
) {
    LATER.with_borrow_mut(|gone| {
        let had = gone.len();
        KEPT.with_borrow_mut(|k| k.keep(opened, address, end, span, holder_end, copy, object, gone));
        let let_go = (gone.len() - had) as u64;
        if let_go > 0 {
            count(LET_GO, let_go);
        }
    });
    count(KEPT_N, 1);
}

/// Counts of the per-frame line ([`count`]).
const HITS: usize = 0;
const MISSES: usize = 1;
const KEPT_N: usize = 2;
const LET_GO: usize = 3;
const HOLDS: usize = 4;
const HOLDS_FIRST: usize = 5;
const OPEN_NOTES: usize = 6;
const COUNTED: usize = 7;

/// Since the last line: [`HITS`] .. [`OPEN_NOTES`].
static COUNTS: [std::sync::atomic::AtomicU64; COUNTED] = [const { std::sync::atomic::AtomicU64::new(0) }; COUNTED];

/// The table's count (`crate::shadow::changes`), the frame and the time
/// (ms) at the last line.
static LAST_LINE: Mutex<(u64, u64, u64)> = Mutex::new((0, 0, 0));

/// Adds `n` to the calling thread's count `what`; every 1024 counts of the
/// thread they go to [`COUNTS`] (no shared line written per ask), and once
/// a second one thread says the line.
fn count(what: usize, n: u64) {
    let mut mine = MINE.get();
    mine[what] += n;
    if mine.iter().sum::<u64>() < 1024 {
        MINE.set(mine);
        return;
    }
    MINE.set([0; COUNTED]);
    for (c, n) in COUNTS.iter().zip(mine) {
        if n > 0 {
            c.fetch_add(n, Ordering::Relaxed);
        }
    }
    say();
}

/// The per-frame line, at most once a second.
fn say() {
    let now = crate::host::now_ms();
    let Ok(mut last) = LAST_LINE.try_lock() else { return };
    if now < last.2 + 1000 {
        return;
    }
    let changes = crate::shadow::changes();
    let frame = crate::frame::current();
    let (changes_then, frame_then, then) = *last;
    *last = (changes, frame, now);
    drop(last);
    let n: Vec<u64> = COUNTS.iter().map(|c| c.swap(0, Ordering::Relaxed)).collect();
    if then == 0 {
        return;
    }
    let frames = frame.saturating_sub(frame_then).max(1) as f64;
    let f = |k: usize| n[k] as f64 / frames;
    tracing::info!(
        "found copies per frame (DARNER_PORTED_CORE_FINDCACHE): kept answers {:.0} hits, {:.0} misses, {:.0} kept, {:.0} let go;          the table of title buffers changed {:.0} times; lists held a copy {:.0} times, {:.0} of them first holds;          open uses noted {:.1} (counts of the threads' last 1024 left out)",
        f(HITS),
        f(MISSES),
        f(KEPT_N),
        f(LET_GO),
        changes.saturating_sub(changes_then) as f64 / frames,
        f(HOLDS),
        f(HOLDS_FIRST),
        f(OPEN_NOTES)
    );
}

/// Places of a list's `lately`.
const HELD_LATELY: usize = 8;

/// What a host list holds of this part: the copies it holds until its
/// reset, once each, and the buffer objects it used under an open write
/// lock until its submission takes them.
pub(crate) struct ListHeld<C, O> {
    /// Copies the list holds, each at the place its address falls on, 0 for
    /// none: [`ListHeld::hold_copy`] of one of them returns with no lock.
    /// Written with `held` locked, and emptied with it ([`ListHeld::clear`]),
    /// so a copy found here is held.
    lately: [AtomicUsize; HELD_LATELY],
    held: Mutex<Held<C, O>>,
    /// Whether `held` has an open use noted.
    open_used: AtomicBool,
}

/// Hashes a copy's address (a key of [`Held::copies`]) with one multiply.
#[derive(Default)]
struct AddressHasher(u64);

impl std::hash::Hasher for AddressHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.rotate_left(8) ^ u64::from(b);
        }
        self.0 = self.0.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }

    fn write_usize(&mut self, n: usize) {
        self.0 = ((n as u64) >> 4).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

struct Held<C, O> {
    copies: HashMap<usize, Arc<C>, std::hash::BuildHasherDefault<AddressHasher>>,
    open_uses: Vec<Arc<O>>,
}

impl<C, O> Default for ListHeld<C, O> {
    fn default() -> Self {
        Self {
            lately: Default::default(),
            held: Mutex::new(Held {
                copies: HashMap::default(),
                open_uses: Vec::new(),
            }),
            open_used: AtomicBool::new(false),
        }
    }
}

/// A host list's ([`crate::host::HostList`]).
pub(crate) type OnList = ListHeld<crate::shadow::Shadow, crate::bufobj::Object>;

impl<C, O> ListHeld<C, O> {
    fn held(&self) -> std::sync::MutexGuard<'_, Held<C, O>> {
        self.held.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Holds `copy` until the list is reset, once however often it is
    /// asked. Whether this was the list's first hold of it.
    pub(crate) fn hold_copy(&self, copy: &Arc<C>) -> bool {
        let key = Arc::as_ptr(copy) as usize;
        // (A copy is its own line of memory at least: the bits above 6.)
        let lately = &self.lately[(key >> 6) % HELD_LATELY];
        if lately.load(Ordering::Relaxed) == key {
            count(HOLDS, 1);
            return false;
        }
        let mut held = self.held();
        let first = match held.copies.entry(key) {
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert(copy.clone());
                true
            }
            std::collections::hash_map::Entry::Occupied(_) => false,
        };
        lately.store(key, Ordering::Relaxed);
        drop(held);
        count(HOLDS, 1);
        if first {
            count(HOLDS_FIRST, 1);
        }
        first
    }

    /// The list uses the buffer object `object` while a write lock on it is
    /// open: noted once per object. Whether this was the list's first such
    /// use of it.
    pub(crate) fn note_open_use(&self, object: &Arc<O>) -> bool {
        let mut held = self.held();
        if held.open_uses.iter().any(|o| Arc::ptr_eq(o, object)) {
            return false;
        }
        held.open_uses.push(object.clone());
        self.open_used.store(true, Ordering::Relaxed);
        drop(held);
        count(OPEN_NOTES, 1);
        true
    }

    /// The buffer objects noted by [`ListHeld::note_open_use`] since the
    /// list's reset or the last take, taken (at the list's submission).
    pub(crate) fn take_open_uses(&self) -> Vec<Arc<O>> {
        if !self.open_used.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let mut held = self.held();
        self.open_used.store(false, Ordering::Relaxed);
        std::mem::take(&mut held.open_uses)
    }

    /// The list was reset (after its last submission finished, or without
    /// one): what it held goes.
    pub(crate) fn clear(&self) {
        let (copies, uses) = {
            let mut held = self.held();
            for l in &self.lately {
                l.store(0, Ordering::Relaxed);
            }
            self.open_used.store(false, Ordering::Relaxed);
            let copies: Vec<Arc<C>> = held.copies.drain().map(|(_, c)| c).collect();
            (copies, std::mem::take(&mut held.open_uses))
        };
        drop(copies);
        drop(uses);
    }

    #[cfg(test)]
    fn copies(&self) -> usize {
        self.held().copies.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    struct Obj(AtomicBool);

    impl Stands for Obj {
        fn stands(&self) -> bool {
            self.0.load(Ordering::Relaxed)
        }
    }

    type Map = BTreeMap<(u64, usize), u64>;

    /// The table's answer, as the layer's index gives it: the last buffer in
    /// order that starts at or below `address` and ends at or after `end`.
    fn holder(map: &Map, address: u64, end: u64) -> Option<(u64, usize)> {
        map.range(..=(address, usize::MAX)).rev().find(|(_, e)| **e >= end).map(|(k, _)| *k)
    }

    fn span_of(map: &Map, address: u64, holder: (u64, usize)) -> Option<(u64, u64)> {
        let below = map.range(..=(address, usize::MAX)).rev().map(|(k, e)| (*k, *e));
        let next = map
            .range((std::ops::Bound::Excluded((address, usize::MAX)), std::ops::Bound::Unbounded))
            .next()
            .map(|(k, _)| k.0);
        span(address, below, next, holder)
    }

    /// Every ask inside a kept answer's span, ending at or below the
    /// holder's end, finds the same holder in the table: buffers inside
    /// buffers, buffers sharing a start, and buffers passed over.
    #[test]
    fn a_span_answers_as_the_table() {
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..200 {
            let mut map = Map::new();
            for r in 0..(next() % 24) as usize {
                let start = next() % 0x400;
                let len = 1 + next() % 0x200;
                map.insert((start, r), start + len);
            }
            for _ in 0..64 {
                let address = next() % 0x600;
                let end = address + 1 + next() % 0x80;
                let Some(h) = holder(&map, address, end) else { continue };
                let Some((from, until)) = span_of(&map, address, h) else { continue };
                assert!(from <= address && address < until);
                let h_end = map[&h];
                for a in from..until.min(0x700) {
                    for e in [a + 1, h_end.min(a + 7), h_end] {
                        if e > a && e <= h_end {
                            assert_eq!(holder(&map, a, e), Some(h), "ask {a:#x}..{e:#x} span {from:#x}..{until:#x}");
                        }
                    }
                }
            }
        }
    }

    fn answers() -> Answers<u32, Obj> {
        Answers::default()
    }

    /// A change of the table ends every answer: the next ask finds none and
    /// lets them go with their copies; an answer given before the change is
    /// never handed out after it.
    #[test]
    fn a_change_of_the_table_ends_every_answer() {
        let mut k = answers();
        let mut gone = Vec::new();
        k.keep(5, 0x1000, 0x1010, (0x1000, 0x2000), 0x1800, &7, None, &mut gone);
        k.keep(5, 0x3000, 0x3010, (0x3000, 0x4000), 0x3800, &9, None, &mut gone);
        assert!(gone.is_empty());
        assert_eq!(k.ask(0x1000, 0x1010, 5, &mut gone).as_deref(), Some(&7));
        // Inside the span, a different ask: the latest answers meet it.
        assert_eq!(k.ask(0x1200, 0x1300, 5, &mut gone).as_deref(), Some(&7));
        assert_eq!(k.ask(0x3004, 0x3008, 5, &mut gone).as_deref(), Some(&9));
        // Past the holder's end, or outside the span: not met.
        assert_eq!(k.ask(0x1200, 0x1900, 5, &mut gone), None);
        assert_eq!(k.ask(0x2000, 0x2010, 5, &mut gone), None);
        // A release or a re-register moved the count on.
        assert_eq!(k.ask(0x1000, 0x1010, 6, &mut gone), None);
        assert_eq!(gone.len(), 2 + 2, "places and latest both let go");
        assert_eq!(k.kept(), 0);
        gone.clear();
        assert_eq!(k.ask(0x3000, 0x3010, 6, &mut gone), None);
        assert_eq!(k.ask(0x3000, 0x3010, 5, &mut gone), None, "an older count never meets");
    }

    /// An answer kept at a count lets go of the answers of an older one.
    #[test]
    fn keeping_at_a_new_count_lets_the_old_go() {
        let mut k = answers();
        let mut gone = Vec::new();
        k.keep(1, 0x1000, 0x1010, (0x1000, 0x2000), 0x1800, &7, None, &mut gone);
        k.keep(2, 0x3000, 0x3010, (0x3000, 0x4000), 0x3800, &9, None, &mut gone);
        assert_eq!(gone.len(), 2);
        assert_eq!(k.ask(0x1000, 0x1010, 2, &mut gone), None);
        assert_eq!(k.ask(0x3000, 0x3010, 2, &mut gone).as_deref(), Some(&9));
    }

    /// A buffer object's uploaded copy is answered only while the object is
    /// in its class, with no change of the table.
    #[test]
    fn an_object_out_of_its_class_is_not_answered() {
        let mut k = answers();
        let mut gone = Vec::new();
        let object = Arc::new(Obj(AtomicBool::new(true)));
        k.keep(3, 0x1000, 0x1010, (0x1000, 0x2000), 0x1800, &7, Some(&object), &mut gone);
        assert_eq!(k.ask(0x1000, 0x1010, 3, &mut gone).as_deref(), Some(&7));
        object.0.store(false, Ordering::Relaxed);
        assert_eq!(k.ask(0x1000, 0x1010, 3, &mut gone), None);
        assert_eq!(k.ask(0x1100, 0x1110, 3, &mut gone), None);
    }

    /// A copy the table let go stays with the thread only until its next
    /// ask at a newer count.
    #[test]
    fn a_let_go_copy_is_held_until_the_next_ask() {
        let mut k: Answers<Arc<u32>, Obj> = Answers::default();
        let mut gone = Vec::new();
        let copy = Arc::new(1u32);
        k.keep(1, 0x1000, 0x1010, (0x1000, 0x2000), 0x1800, &copy, None, &mut gone);
        assert_eq!(Arc::strong_count(&copy), 2);
        assert!(k.ask(0x1000, 0x1010, 2, &mut gone).is_none());
        drop(gone);
        assert_eq!(Arc::strong_count(&copy), 1);
    }

    /// The same place taken by another ask: the old answer goes.
    #[test]
    fn a_place_taken_again_lets_the_old_answer_go() {
        let mut k = answers();
        let mut gone = Vec::new();
        k.keep(1, 0x1000, 0x1010, (0x1000, 0x2000), 0x1800, &7, None, &mut gone);
        k.keep(1, 0x1000, 0x1010, (0x1000, 0x2000), 0x1800, &8, None, &mut gone);
        assert_eq!(k.ask(0x1000, 0x1010, 1, &mut gone).as_deref(), Some(&8));
        assert_eq!(k.filled.len(), 1);
    }

    /// A list holds a copy once however often it is asked, and lets go of
    /// what it held at its reset; the place it remembers is emptied with it.
    #[test]
    fn a_list_holds_a_copy_once_until_its_reset() {
        let list: ListHeld<u32, Obj> = ListHeld::default();
        let a = Arc::new(1u32);
        let b = Arc::new(2u32);
        assert!(list.hold_copy(&a));
        assert!(!list.hold_copy(&a));
        assert!(list.hold_copy(&b));
        assert!(!list.hold_copy(&b));
        assert!(!list.hold_copy(&a));
        assert_eq!(list.copies(), 2);
        assert_eq!(Arc::strong_count(&a), 2);
        list.clear();
        assert_eq!(Arc::strong_count(&a), 1);
        assert_eq!(list.copies(), 0);
        // Held again after the reset, not taken for held by the place.
        assert!(list.hold_copy(&a));
        assert_eq!(Arc::strong_count(&a), 2);
    }

    /// Open uses are noted once per object per list, taken at submission,
    /// and let go at the reset.
    #[test]
    fn open_uses_are_noted_once_per_list() {
        let one: ListHeld<u32, Obj> = ListHeld::default();
        let two: ListHeld<u32, Obj> = ListHeld::default();
        let o = Arc::new(Obj(AtomicBool::new(true)));
        assert!(one.note_open_use(&o));
        assert!(!one.note_open_use(&o));
        assert!(two.note_open_use(&o));
        let taken = one.take_open_uses();
        assert_eq!(taken.len(), 1);
        assert!(one.take_open_uses().is_empty());
        assert!(one.note_open_use(&o), "noted again after the take");
        one.clear();
        assert!(one.take_open_uses().is_empty());
        assert_eq!(two.take_open_uses().len(), 1);
    }
}
