//! The buffer views shaders pick from the view heap by an index, kept in
//! step with the title's heap by events (`DARNER_PORTED_CORE_DESC=1`; from
//! the port source, off by default).
//!
//! A shader that picks a buffer by an index it computes may name any slot
//! of the heap, so `crate::draw`'s pass keeps, per slot that holds a buffer
//! view, the host copy the view reads and the range it reads there, and
//! refreshes every such copy once a frame. What a slot's view reads changes
//! only at one of three events, which are all there are:
//! - the title wrote the slot (`HostHeap::buffer_changes`);
//! - a release ended the view its record names ([`ended`]: the entry of the
//!   view table whose generation moved);
//! - the host copy that answers for the view's memory may be another
//!   ([`changed`]: a title buffer registered or unregistered there, a taken
//!   copy let go, a window made).
//!
//! Without the switch the pass looks again at a sixteenth of the heap's
//! buffer slots at every pass, named or not (72,000 slots: 4,500 a pass),
//! and works out the span of every copy from every slot at every pass. With
//! it a pass looks at the slots an event named since the last one and at no
//! other ([`Picks::begin`]), and the spans are kept as slots are taken and
//! put ([`Span`]). A heap's first pass looks at all of them; a pass after
//! more releases or changes than the logs keep looks at every slot a
//! release or a change could name (those that name a view's entry, those
//! with a watched range), not at every slot of the heap.
//!
//! One thing is Darner's own: a slot a draw read through a table in the last
//! frames is that draw's to make (`HostHeap::copied_tabled`), and the pass
//! leaves it. No event says when that is over, but its table stamp says the
//! last frame it can be a table's unless a draw reads it again: such a slot
//! waits here and is asked again at that frame ([`Look::Tabled`]), not at
//! every pass (the draws' tables are tens of thousands of slots, all asked
//! again at every pass before).
//! And a slot whose view's memory had no host copy at its look is asked
//! again every [`BARE_ROUND`] passes, as every slot was before: a copy that
//! could not be made (memory the title had not mapped yet) can be made
//! later with no event to say so.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed, Ordering::SeqCst};

/// `DARNER_PORTED_CORE_DESC=1`, read once (not switched while the title
/// runs: the logs are only kept with it).
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("DARNER_PORTED_CORE_DESC").is_some_and(|v| v == "1");
        if on {
            tracing::info!(
                "buffer views picked by index: a pass looks at the slots an event named (written, their view ended by a \
                 release, the host copies of their memory changed) and at no other (DARNER_PORTED_CORE_DESC=1)"
            );
        }
        on
    })
}

/// Changes of the host copies buffer views find by address: a count, and
/// the last [`LOG`] of them as (count after it, start, end).
static SEQ: AtomicU64 = AtomicU64::new(0);
static CHANGES: Mutex<VecDeque<(u64, u64, u64)>> = Mutex::new(VecDeque::new());
/// Changes of host copies kept for those that ask what was told since a
/// count ([`changes_in`]).
/// (A frame tells some thousands when the title makes and lets go of
/// buffers; 4,096 were too few to be sure of a pass a frame.)
const LOG: usize = 1 << 16;

/// The host copy that answers for addresses in `[start, end)` may be
/// another from now on (`crate::shadow`, with the copies' table locked: it
/// takes no lock a making holds while it finds a copy).
pub(crate) fn changed(start: u64, end: u64) {
    if end <= start || !on() {
        return;
    }
    let mut log = CHANGES.lock().unwrap_or_else(|e| e.into_inner());
    // Under the lock: the log's counts are in order. (After the change
    // itself: a look that began after this count saw the change.)
    let seq = SEQ.fetch_add(1, SeqCst) + 1;
    if log.len() == LOG {
        log.pop_front();
    }
    log.push_back((seq, start, end));
}

/// The count of changes told ([`changed`]): an answer of `crate::shadow`'s
/// `find` taken while it was this count is what `find` gives while it still
/// is.
pub(crate) fn seq() -> u64 {
    SEQ.load(SeqCst)
}

/// The changes told with counts in `(after, upto]` as (start, end); `None`
/// if the log no longer has them all.
pub(crate) fn changes_in(after: u64, upto: u64) -> Option<Vec<(u64, u64)>> {
    if upto <= after {
        return Some(Vec::new());
    }
    let log = CHANGES.lock().unwrap_or_else(|e| e.into_inner());
    if log.front().is_none_or(|c| c.0 > after + 1) {
        return None;
    }
    Some(log.iter().rev().skip_while(|c| c.0 > upto).take_while(|c| c.0 > after).map(|c| (c.1, c.2)).collect())
}

/// Table entries whose view ended (a release, `crate::descriptor::forget`;
/// Darner's cap on entries of views without a resource): the last
/// [`ENDED_LOG`] of them as (count after it, entry), and in [`ENDED_COUNT`]
/// how many there were.
static ENDED: Mutex<VecDeque<(u64, u32)>> = Mutex::new(VecDeque::new());
static ENDED_COUNT: AtomicU64 = AtomicU64::new(0);
/// Entries [`ENDED`] keeps: after more ends than this between two asks, the
/// asker is told that it does not have them all.
const ENDED_LOG: usize = 1 << 14;

/// The view of table entry `entry` ended. Called under the views' lock,
/// after the entry's generation is changed: a record read after a count
/// names no view that ended at or before it.
pub(crate) fn ended(entry: u32) {
    if !on() {
        return;
    }
    let mut log = ENDED.lock().unwrap_or_else(|e| e.into_inner());
    if log.len() == ENDED_LOG {
        log.pop_front();
    }
    // (The count is given under the log's lock: the log's are in order.)
    log.push_back((ENDED_COUNT.fetch_add(1, SeqCst) + 1, entry));
}

/// How many table entries have ended so far. A record read after this count
/// names a view that ends later only with a later count.
pub(crate) fn ended_count() -> u64 {
    ENDED_COUNT.load(SeqCst)
}

/// The table entries whose views ended with counts in `(after, upto]`;
/// `None` if the log no longer has them all.
pub(crate) fn ended_in(after: u64, upto: u64) -> Option<Vec<u32>> {
    if upto <= after {
        return Some(Vec::new());
    }
    let log = ENDED.lock().unwrap_or_else(|e| e.into_inner());
    if log.front().is_none_or(|e| e.0 > after + 1) {
        return None;
    }
    Some(log.iter().rev().skip_while(|e| e.0 > upto).take_while(|e| e.0 > after).map(|e| e.1).collect())
}

/// A host copy as [`Picks`] keeps it: told apart from every other by its
/// address.
pub(crate) trait Copy: Clone {
    fn key(&self) -> usize;
}

#[cfg(windows)]
impl Copy for std::sync::Arc<crate::shadow::Shadow> {
    fn key(&self) -> usize {
        std::sync::Arc::as_ptr(self) as usize
    }
}

/// Counts for the once-a-second line ([`line`]): passes; passes over all
/// slots (the heap's first); passes whose copy-change log or ended-view log
/// had lost some (each names every slot such events could name); slots
/// left to draws' tables now; of them asked again this second; slots
/// without a copy now; microseconds in the pass on the thread that runs it
/// (whole, choosing the slots, the looks on several threads, the rest after
/// them).
pub(crate) static PASS_COUNTS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
pub(crate) static PASS_MICROS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
const PASSES: usize = 0;
const FULL: usize = 1;
const LOST_CHANGES: usize = 2;
const LOST_ENDS: usize = 3;
const TABLED_NOW: usize = 4;
const BARE_NOW: usize = 5;

/// The parts of a pass's time ([`PASS_MICROS`]).
pub(crate) enum Part {
    Whole = 0,
    Choose = 1,
    Looks = 2,
    After = 3,
}

/// `micros` more in part `part` of the passes.
pub(crate) fn spent(part: Part, micros: u64) {
    PASS_MICROS[part as usize].fetch_add(micros, Relaxed);
}

/// The once-a-second line of the pass over buffer views picked by index:
/// the slots looked at by what named them (`crate::draw::HEAP_PASS_WHY`,
/// counted with the switch or without), and with the switch the passes'
/// kinds and their time on the thread that runs them. Over `frames` frames.
pub(crate) fn line(frames: f64) {
    let why = |i: usize| crate::draw::HEAP_PASS_WHY[i].swap(0, Relaxed) as f64 / frames;
    let [written, released, moved, every, again] = [0, 1, 2, 3, 4].map(why);
    let count = |i: usize| PASS_COUNTS[i].swap(0, Relaxed);
    let [passes, full, lost_changes, lost_ends] = [PASSES, FULL, LOST_CHANGES, LOST_ENDS].map(count);
    let [tabled, bare] = [TABLED_NOW, BARE_NOW].map(|i| PASS_COUNTS[i].load(Relaxed));
    let ms = |i: usize| PASS_MICROS[i].swap(0, Relaxed) as f64 / 1e3 / frames;
    let [whole, choose, looks, after] = [0, 1, 2, 3].map(ms);
    if written + released + moved + every + again == 0.0 && passes == 0 {
        return;
    }
    tracing::info!(
        "heap buffer pass per frame: slots looked at {written:.0} written, {released:.0} their view ended, {moved:.0} their \
         copies changed, {every:.0} in passes over all, {again:.0} asked again (table's or without a copy at their \
         look); DARNER_PORTED_CORE_DESC={}: {passes} passes, {full} over all, {lost_changes} after the copy-change log \
         lost some, {lost_ends} after the ended-view log lost some; {tabled} slots left to draws' tables, {bare} without \
         a copy; {whole:.2} ms a frame in the pass (choosing {choose:.2}, looking {looks:.2}, after {after:.2})",
        u8::from(on()),
    );
}

/// What the pass keeps of a title slot from pass to pass.
pub(crate) struct Picked<C> {
    /// The host copy the slot's view reads and the range `[from, to)` it
    /// reads there; none while its memory has no copy.
    pub(crate) copy: Option<(C, u64, u64)>,
    /// The title memory whose host copies decide `copy` ([`watched`]).
    pub(crate) watch: (u64, u64),
    /// The view table's entry the slot's record names, if it names one.
    pub(crate) entry: Option<u32>,
}

/// What a pass found at a slot it looked at.
pub(crate) enum Look<C> {
    /// No buffer view (none, another kind, an empty range).
    Nothing,
    /// A draw's table's, left to the draw until the frame given at least
    /// (`HostHeap::copied_tabled_until`): asked again then.
    Tabled(u64),
    /// A buffer view.
    View(Picked<C>),
}

/// The views of [`Picks`]' slots that read one host copy: where they begin
/// and end in title memory, each with the number of views there. The span
/// they cover is from the lowest beginning to the highest end.
struct Span<C> {
    copy: C,
    from: BTreeMap<u64, u32>,
    to: BTreeMap<u64, u32>,
}

/// The pass's slots of one host heap, with what names the ones to look at
/// again: a release by the entry of the view it ends, a change of host
/// copies by the memory it is told for.
pub(crate) struct Picks<C> {
    passes: u64,
    /// The counts of copy changes ([`seq`]) and of ended views
    /// ([`ended_count`]) the last pass began at.
    seq: u64,
    ended: u64,
    slots: crate::host::FastMap<u32, Picked<C>>,
    /// (entry, slot) of the slots whose record names a table entry.
    by_entry: BTreeSet<(u32, u32)>,
    /// The slots of each watched range.
    by_watch: BTreeMap<(u64, u64), BTreeSet<u32>>,
    /// Per host copy that slots' views read: what they read of it
    /// ([`Span`]). Kept as slots are taken and put: a pass refreshes each
    /// copy over the span its views cover, and working the spans out from
    /// every slot at every pass was most of the pass (some 80,000 slots for
    /// 6,400 copies, each hashed into a map made anew).
    spans: crate::host::FastMap<usize, Span<C>>,
    /// The slots whose view reads a copy.
    views: u32,
    /// The slots left to a draw's table at their last look ([`Look::Tabled`]),
    /// each with the frame it is asked again at, and those slots by that
    /// frame (a slot is asked when its frame here is still its own).
    tabled: crate::host::FastMap<u32, u64>,
    tabled_due: BTreeMap<u64, Vec<u32>>,
    /// The frame of the pass that began last.
    frame: u64,
    /// The slots whose view's memory had no host copy at their last look.
    bare: BTreeSet<u32>,
}

/// Passes after which a slot whose view's memory had no host copy is looked
/// at again (the round every slot had before, `crate::draw`'s).
const BARE_ROUND: u64 = 16;

impl<C> Default for Picks<C> {
    fn default() -> Self {
        Self {
            passes: 0,
            seq: 0,
            ended: 0,
            slots: Default::default(),
            by_entry: BTreeSet::new(),
            by_watch: BTreeMap::new(),
            spans: Default::default(),
            views: 0,
            tabled: Default::default(),
            tabled_due: BTreeMap::new(),
            frame: 0,
            bare: BTreeSet::new(),
        }
    }
}

/// The slots a pass looks at, by what named them: the slot was written; a
/// release ended its view; the host copies of its memory changed; a pass
/// over every slot; left to a draw's table at the last look, or without a
/// host copy then and at its turn.
pub(crate) type Why = [u64; 5];

impl<C: Copy> Picks<C> {
    /// A pass begins: the slots to look at, in order and each once, whether
    /// they are all of the heap's, and their counts by what named them.
    /// `frame`: the pass's; `written`: the slots the title wrote since the
    /// last pass; `every`: all the slots of the heap that hold buffer views.
    pub(crate) fn begin(&mut self, frame: u64, written: Vec<u32>, every: impl FnOnce() -> Vec<u32>) -> (Vec<u32>, bool, Why) {
        // The counts before anything is resolved: what this pass finds
        // shows every change and release up to them, and a later one names
        // its slots at the next pass.
        let (seq, ended) = (seq(), ended_count());
        let changes = changes_in(self.seq, seq);
        let entries = ended_in(self.ended, ended);
        let out = self.begin_at((seq, ended), frame, changes, entries, written, every);
        PASS_COUNTS[PASSES].fetch_add(1, Relaxed);
        PASS_COUNTS[TABLED_NOW].store(self.tabled.len() as u64, Relaxed);
        PASS_COUNTS[BARE_NOW].store(self.bare.len() as u64, Relaxed);
        out
    }

    /// [`Picks::begin`] at the counts `now` (of copy changes, of ended
    /// views), with the changes and the ended entries since the last pass's
    /// (`None`: their log no longer has them all).
    fn begin_at(
        &mut self,
        now: (u64, u64),
        frame: u64,
        changes: Option<Vec<(u64, u64)>>,
        entries: Option<Vec<u32>>,
        written: Vec<u32>,
        every: impl FnOnce() -> Vec<u32>,
    ) -> (Vec<u32>, bool, Why) {
        self.frame = frame;
        let mut slots = written;
        let mut why = [0u64; 5];
        let all = if self.passes == 0 {
            slots.extend(every());
            slots.extend(self.slots.keys().copied());
            slots.extend(self.tabled.keys().copied());
            self.tabled_due.clear();
            true
        } else {
            let written = slots.len();
            // A release can name only a slot whose record names a view's
            // entry: with the log short of some, all of those.
            match entries {
                Some(entries) => {
                    for entry in entries {
                        slots.extend(self.by_entry.range((entry, 0)..=(entry, u32::MAX)).map(|&(_, slot)| slot));
                    }
                }
                None => {
                    PASS_COUNTS[LOST_ENDS].fetch_add(1, Relaxed);
                    slots.extend(self.by_entry.iter().map(|&(_, slot)| slot));
                }
            }
            let released = slots.len();
            // A change of copies can name only a slot with a watched range:
            // with the log short of some, all of those.
            match changes {
                Some(changes) if !changes.is_empty() => {
                    let changes = joined(changes);
                    for (watch, at) in &self.by_watch {
                        if meets(&changes, *watch) {
                            slots.extend(at.iter().copied());
                        }
                    }
                }
                Some(_) => {}
                None => {
                    PASS_COUNTS[LOST_CHANGES].fetch_add(1, Relaxed);
                    for at in self.by_watch.values() {
                        slots.extend(at.iter().copied());
                    }
                }
            }
            let moved = slots.len();
            // The table's slots whose frame came (still theirs: a slot looked
            // at since has another, or none).
            let later = self.tabled_due.split_off(&(frame + 1));
            for (due, at) in std::mem::replace(&mut self.tabled_due, later) {
                slots.extend(at.into_iter().filter(|slot| self.tabled.get(slot) == Some(&due)));
            }
            let turn = (self.passes % BARE_ROUND) as u32;
            slots.extend(self.bare.iter().copied().filter(|slot| slot % BARE_ROUND as u32 == turn));
            why[0] = written as u64;
            why[1] = (released - written) as u64;
            why[2] = (moved - released) as u64;
            why[4] = (slots.len() - moved) as u64;
            false
        };
        slots.sort_unstable();
        slots.dedup();
        if all {
            why[3] = slots.len() as u64;
            PASS_COUNTS[FULL].fetch_add(1, Relaxed);
        }
        (self.seq, self.ended) = now;
        self.passes += 1;
        (slots, all, why)
    }

    /// The pass looked at `slot` and found `now` there.
    pub(crate) fn looked(&mut self, slot: u32, now: Look<C>) {
        self.take(slot);
        match now {
            Look::Nothing => {}
            Look::Tabled(until) => {
                // Asked again at the last frame the stamp gives (a stamp
                // may be put a frame back by a thread that read the frame
                // before it moved on), and never before the next pass.
                let due = until.max(self.frame + 1);
                self.tabled.insert(slot, due);
                self.tabled_due.entry(due).or_default().push(slot);
            }
            Look::View(picked) => self.put(slot, picked),
        }
    }

    fn take(&mut self, slot: u32) -> Option<Picked<C>> {
        self.tabled.remove(&slot);
        self.bare.remove(&slot);
        let was = self.slots.remove(&slot)?;
        if let Some(entry) = was.entry {
            self.by_entry.remove(&(entry, slot));
        }
        if let Some((copy, from, to)) = &was.copy {
            let key = copy.key();
            if let Some(span) = self.spans.get_mut(&key) {
                for (ends, at) in [(&mut span.from, from), (&mut span.to, to)] {
                    if let Some(n) = ends.get_mut(at) {
                        *n -= 1;
                        if *n == 0 {
                            ends.remove(at);
                        }
                    }
                }
                if span.from.is_empty() {
                    self.spans.remove(&key);
                }
                self.views -= 1;
            }
        }
        if let Some(at) = self.by_watch.get_mut(&was.watch) {
            at.remove(&slot);
            if at.is_empty() {
                self.by_watch.remove(&was.watch);
            }
        }
        Some(was)
    }

    fn put(&mut self, slot: u32, picked: Picked<C>) {
        if let Some(entry) = picked.entry {
            self.by_entry.insert((entry, slot));
        }
        if let Some((copy, from, to)) = &picked.copy {
            let span = self.spans.entry(copy.key()).or_insert_with(|| Span {
                copy: copy.clone(),
                from: Default::default(),
                to: Default::default(),
            });
            *span.from.entry(*from).or_default() += 1;
            *span.to.entry(*to).or_default() += 1;
            self.views += 1;
        } else {
            self.bare.insert(slot);
        }
        self.by_watch.entry(picked.watch).or_default().insert(slot);
        self.slots.insert(slot, picked);
    }

    /// Per host copy the slots' views read: the copy, and the span
    /// `[from, to)` of title memory its views cover.
    pub(crate) fn spans(&self) -> impl Iterator<Item = (&C, u64, u64)> {
        self.spans
            .values()
            .filter_map(|span| Some((&span.copy, *span.from.keys().next()?, *span.to.keys().next_back()?)))
    }

    /// How many host copies the slots' views read.
    pub(crate) fn copies(&self) -> usize {
        self.spans.len()
    }

    /// How many slots' views read a copy.
    pub(crate) fn views(&self) -> u32 {
        self.views
    }
}

/// `ranges` in order, those that meet joined.
fn joined(mut ranges: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    if ranges.len() < 2 {
        return ranges;
    }
    ranges.sort_unstable();
    let mut out = 0;
    for i in 1..ranges.len() {
        let (start, end) = ranges[i];
        if start <= ranges[out].1 {
            ranges[out].1 = ranges[out].1.max(end);
        } else {
            out += 1;
            ranges[out] = (start, end);
        }
    }
    ranges.truncate(out + 1);
    ranges
}

/// Whether one of the ranges of [`joined`] meets `[start, end)`.
fn meets(joined: &[(u64, u64)], (start, end): (u64, u64)) -> bool {
    // The first that ends past `start`: they are apart, so in order by
    // their ends too.
    let k = joined.partition_point(|r| r.1 <= start);
    joined.get(k).is_some_and(|r| r.0 < end)
}

/// The title memory `[start, end)` whose host copies decide which copy
/// buffer view `view` reads (`crate::descriptor::host::buffer_copy`): the
/// range the view reads together with the whole buffer it is of. While no
/// change of the copies there is told ([`changed`]), the answer stands.
/// `None` for other views and empty ranges.
#[cfg(windows)]
fn watched(view: &crate::descriptor::View) -> Option<(u64, u64)> {
    let (address, len) = crate::descriptor::host::buffer_range(view)?;
    if len == 0 {
        return None;
    }
    let end = address.saturating_add(len);
    Some(crate::descriptor::host::buffer_extent(view).map_or((address, end), |(base, width)| {
        (base.min(address), base.saturating_add(width.max(1)).max(end))
    }))
}

/// What the pass keeps of title slot `index` of `host`, whose record is at
/// `handle`, after its look found `copy` there (the host copy its view
/// reads and the range it reads of it, if its memory has one).
#[cfg(windows)]
pub(crate) fn look(
    host: &crate::descriptor::host::HostHeap,
    index: u32,
    handle: Option<u64>,
    frame: u64,
    copy: Option<&(std::sync::Arc<crate::shadow::Shadow>, u64, u64)>,
) -> Look<std::sync::Arc<crate::shadow::Shadow>> {
    if let Some(until) = host.copied_tabled_until(index, frame) {
        return Look::Tabled(until);
    }
    let Some(handle) = handle else {
        return Look::Nothing;
    };
    let Some(watch) = crate::descriptor::view(handle).as_ref().and_then(watched) else {
        return Look::Nothing;
    };
    Look::View(Picked { copy: copy.cloned(), watch, entry: crate::descriptor::entry_at(handle) })
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Copy for usize {
        fn key(&self) -> usize {
            *self
        }
    }

    fn view(copy: Option<(usize, u64, u64)>, watch: (u64, u64), entry: Option<u32>) -> Look<usize> {
        Look::View(Picked { copy, watch, entry })
    }

    fn none() -> Vec<u32> {
        panic!("every slot asked for")
    }

    #[test]
    fn ranges_join_and_meet() {
        let j = joined(vec![(30, 40), (0, 10), (10, 20), (35, 50)]);
        assert_eq!(j, vec![(0, 20), (30, 50)]);
        assert!(meets(&j, (19, 21)));
        assert!(!meets(&j, (20, 30)));
        assert!(meets(&j, (29, 31)));
        assert!(!meets(&j, (50, 60)));
        assert!(!meets(&[], (0, 1)));
    }

    #[test]
    fn the_first_pass_looks_at_every_slot() {
        let mut picks = Picks::<usize>::default();
        let (slots, all, why) = picks.begin_at((0, 0), 0, Some(Vec::new()), Some(Vec::new()), vec![7], || vec![1, 2, 7]);
        assert_eq!((slots, all, why), (vec![1, 2, 7], true, [0, 0, 0, 3, 0]));
    }

    #[test]
    fn a_pass_looks_at_what_events_named_and_no_other() {
        let mut picks = Picks::<usize>::default();
        picks.begin_at((0, 0), 0, Some(Vec::new()), Some(Vec::new()), Vec::new(), || vec![1, 2, 3, 4]);
        picks.looked(1, view(Some((100, 0x1000, 0x1100)), (0x1000, 0x2000), Some(5)));
        picks.looked(2, view(Some((100, 0x1800, 0x1900)), (0x1000, 0x2000), None));
        picks.looked(3, view(Some((200, 0x9000, 0x9100)), (0x9000, 0x9100), Some(6)));
        picks.looked(4, view(None, (0x5000, 0x5100), Some(5)));
        // Nothing happened: nothing is looked at.
        let (slots, all, why) = picks.begin_at((0, 0), 0, Some(Vec::new()), Some(Vec::new()), Vec::new(), none);
        assert_eq!((slots, all, why), (Vec::new(), false, [0; 5]));
        // A write, a release of entry 5, a change that meets the first watch.
        let (slots, all, why) =
            picks.begin_at((1, 1), 0, Some(vec![(0x1fff, 0x3000)]), Some(vec![5]), vec![3], none);
        assert_eq!((slots, all), (vec![1, 2, 3, 4], false));
        assert_eq!(why, [1, 2, 2, 0, 0]);
        // A change beside every watch names nothing.
        let (slots, ..) = picks.begin_at((2, 1), 0, Some(vec![(0x2000, 0x5000), (0x5100, 0x9000)]), Some(Vec::new()), Vec::new(), none);
        assert!(slots.is_empty());
    }

    #[test]
    fn a_log_that_lost_some_names_every_slot_it_could_name() {
        let mut picks = Picks::<usize>::default();
        picks.begin_at((0, 0), 0, Some(Vec::new()), Some(Vec::new()), Vec::new(), Vec::new);
        picks.looked(9, view(Some((100, 0, 1)), (0, 1), None));
        picks.looked(7, view(Some((100, 0x10, 0x11)), (0x10, 0x11), Some(3)));
        // Copy changes lost: every watched slot, no pass over all.
        let (slots, all, why) = picks.begin_at((5, 0), 1, None, Some(Vec::new()), Vec::new(), none);
        assert_eq!((slots, all, why), (vec![7, 9], false, [0, 0, 2, 0, 0]));
        // Ends lost: every slot that names an entry.
        let (slots, all, why) = picks.begin_at((5, 9), 2, Some(Vec::new()), None, Vec::new(), none);
        assert_eq!((slots, all, why), (vec![7], false, [0, 1, 0, 0, 0]));
        // Only the heap's first pass is over all.
        let mut picks = Picks::<usize>::default();
        let (slots, all, _) = picks.begin_at((5, 9), 0, None, None, Vec::new(), || vec![1]);
        assert_eq!((slots, all), (vec![1], true));
    }

    #[test]
    fn spans_follow_the_slots() {
        let mut picks = Picks::<usize>::default();
        picks.looked(1, view(Some((100, 0x1000, 0x1100)), (0x1000, 0x2000), None));
        picks.looked(2, view(Some((100, 0x1800, 0x1900)), (0x1000, 0x2000), None));
        picks.looked(3, view(Some((100, 0x1000, 0x1100)), (0x1000, 0x2000), None));
        picks.looked(4, view(Some((200, 0x9000, 0x9100)), (0x9000, 0x9100), None));
        let spans = |picks: &Picks<usize>| {
            let mut spans: Vec<(usize, u64, u64)> = picks.spans().map(|(c, from, to)| (*c, from, to)).collect();
            spans.sort_unstable();
            spans
        };
        assert_eq!(spans(&picks), vec![(100, 0x1000, 0x1900), (200, 0x9000, 0x9100)]);
        assert_eq!((picks.views(), picks.copies()), (4, 2));
        // The highest end goes, one of two at the lowest beginning goes.
        picks.looked(2, Look::Nothing);
        picks.looked(1, Look::Nothing);
        assert_eq!(spans(&picks), vec![(100, 0x1000, 0x1100), (200, 0x9000, 0x9100)]);
        // A slot made on another copy leaves the first.
        picks.looked(3, view(Some((200, 0x8000, 0x8100)), (0x8000, 0x8100), None));
        assert_eq!(spans(&picks), vec![(200, 0x8000, 0x9100)]);
        assert_eq!((picks.views(), picks.copies()), (2, 1));
        assert!(picks.by_watch.keys().eq([(0x8000, 0x8100), (0x9000, 0x9100)].iter()));
    }

    #[test]
    fn a_slot_left_to_a_table_is_asked_again_at_its_frame() {
        let mut picks = Picks::<usize>::default();
        let empty = |picks: &mut Picks<usize>, frame| {
            picks.begin_at((0, 0), frame, Some(Vec::new()), Some(Vec::new()), Vec::new(), none)
        };
        picks.begin_at((0, 0), 10, Some(Vec::new()), Some(Vec::new()), Vec::new(), Vec::new);
        picks.looked(4, view(Some((100, 0, 16)), (0, 16), None));
        // A table's until frame 14: not asked at 11 to 13.
        picks.looked(4, Look::Tabled(14));
        assert_eq!((picks.views(), picks.copies()), (0, 0));
        for frame in 11..14 {
            assert!(empty(&mut picks, frame).0.is_empty());
        }
        let (slots, _, why) = empty(&mut picks, 14);
        assert_eq!((slots, why), (vec![4], [0, 0, 0, 0, 1]));
        // Still the table's at its last frame: asked again at the next pass,
        // even one some frames later.
        picks.looked(4, Look::Tabled(14));
        assert_eq!(empty(&mut picks, 17).0, vec![4]);
        picks.looked(4, view(Some((100, 0, 16)), (0, 16), None));
        assert!(empty(&mut picks, 18).0.is_empty());
        // A slot written meanwhile is looked at as written, and its old frame
        // asks nothing.
        picks.looked(4, Look::Tabled(30));
        let (slots, ..) = picks.begin_at((0, 0), 19, Some(Vec::new()), Some(Vec::new()), vec![4], none);
        assert_eq!(slots, vec![4]);
        picks.looked(4, Look::Tabled(40));
        assert!(empty(&mut picks, 30).0.is_empty());
        assert_eq!(empty(&mut picks, 40).0, vec![4]);
    }

    #[test]
    fn a_slot_without_a_copy_is_asked_again_at_its_turn() {
        let mut picks = Picks::<usize>::default();
        picks.begin_at((0, 0), 0, Some(Vec::new()), Some(Vec::new()), Vec::new(), Vec::new);
        picks.looked(3, view(None, (0, 16), None));
        let mut asked = 0;
        for _ in 0..BARE_ROUND * 2 {
            let (slots, all, _) = picks.begin_at((0, 0), 0, Some(Vec::new()), Some(Vec::new()), Vec::new(), none);
            assert!(!all);
            asked += slots.len();
        }
        assert_eq!(asked, 2);
        // With a copy it waits for an event.
        picks.looked(3, view(Some((100, 0, 16)), (0, 16), None));
        for _ in 0..BARE_ROUND {
            assert!(picks.begin_at((0, 0), 0, Some(Vec::new()), Some(Vec::new()), Vec::new(), none).0.is_empty());
        }
    }

    #[test]
    fn the_logs_give_what_was_told_between_two_counts() {
        // (The logs are the process's: only this test tells them, and only
        // with the switch, which no test sets, would `changed` keep one.)
        let mut log = CHANGES.lock().unwrap();
        for seq in 1..=3u64 {
            log.push_back((SEQ.fetch_add(1, SeqCst) + 1, seq * 0x100, seq * 0x100 + 0x10));
        }
        drop(log);
        let now = seq();
        assert_eq!(changes_in(now, now), Some(Vec::new()));
        assert_eq!(changes_in(now - 2, now), Some(vec![(0x300, 0x310), (0x200, 0x210)]));
        assert_eq!(changes_in(now - 2, now - 1), Some(vec![(0x200, 0x210)]));
        // Older than the log's first: not all there.
        let mut log = CHANGES.lock().unwrap();
        let first = log.front().unwrap().0;
        log.pop_front();
        drop(log);
        assert_eq!(changes_in(first - 1, now), None);
        assert!(changes_in(first, now).is_some());
    }
}
