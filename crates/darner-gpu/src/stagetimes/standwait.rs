//! How long a texture slot shows a stand-in before its real texture is made
//! there, and what the wait consisted of (with [`super::on`],
//! `DARNER_STREAM_STAGES=1`; a measurement, it changes nothing).
//!
//! Why: at 2560x1440 a quarter of the texture slots the title writes are not
//! ready at once (`noneutral`'s line: 721,368 "later" of 2,885,145, against
//! 15 % at a lower resolution), and the stage line found decoding and
//! uploading on time; what was not known is how long such a slot waits and
//! for what.
//!
//! A title slot written with a texture view that is not ready (`noneutral`'s
//! sites later, at once, shown after, new later: [`Began`] says which, and
//! for "at once" why the host made no view) is noted with the time and the
//! record. While it waits, the texture pass notes what it found of it
//! ([`saw`]: memory not mapped, the card without room, staging refused, the
//! pass out of time or bytes before it, its upload listed, its bytes there
//! already). When the slot is made from a record (`descriptor::host`'s
//! `mirror_inner`, the flips after an upload, a bake's publish) the wait
//! ends ([`ready`]) and is given one cause ([`Cause`], the first that
//! applies), with the newest streaming write over its memory
//! ([`super::newest_mark`]) to tell bytes streamed after the slot's write.
//!
//! Every 5 s, after the stage line, two lines: `stand-ins
//! (DARNER_STREAM_STAGES)` and `stand-in waits by cause`.
//!
//! Cost with the switch off: the switch test. With it on: a slot noted takes
//! one of 16 locks (by its index) at its write, at what the pass saw of it
//! and when it is made; a slot not noted is told apart by a table of 65,536
//! counts (no lock), so the draws' own makes of ready slots take no lock.
//! Bounded: at most [`MOST_WAITING`] slots noted (the oldest let go,
//! counted), [`MOST_DONE`] waits kept a period (the rest counted), a slot
//! noted for [`GIVE_UP_MS`] is let go (counted).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

use super::{Spread, spread};

/// What the slot's write knew of why its texture was not ready.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Began {
    /// Later: a view of placed memory, made by the texture pass or a draw's
    /// table only.
    Placed,
    /// Later: a texture object with no host copy yet (made at its first
    /// use: `descriptor::make_waiting`).
    NoCopy,
    /// At once: the host refused the host copy or put it off.
    Refused,
    /// At once: a view of placed memory whose texture is not made.
    PlacedNotMade,
    /// At once: a view the host does not allow, or another reason.
    NotAllowed,
    /// Shown after: its upload recorded in a list, shown when that has run.
    Upload,
    /// New later: shown when the lists sent before it have run.
    ListsBefore,
}

const SITES: usize = 4;

impl Began {
    /// `noneutral`'s site: later, at once, shown after, new later.
    fn site(self) -> usize {
        match self {
            Began::Placed | Began::NoCopy => 0,
            Began::Refused | Began::PlacedNotMade | Began::NotAllowed => 1,
            Began::Upload => 2,
            Began::ListsBefore => 3,
        }
    }
}

/// What the texture pass found of a waiting slot ([`saw`]).
pub(crate) const UNMAPPED: u16 = 1;
/// Partly mapped, nothing more since the last look.
pub(crate) const PARTLY: u16 = 2;
/// Held back: the card had no room.
pub(crate) const NO_ROOM: u16 = 4;
/// The pass stopped at it: staging, commit or upload refused.
pub(crate) const STAGING: u16 = 8;
/// The pass ran out of time or bytes before it.
pub(crate) const BUDGET: u16 = 16;
/// Its bytes were there already: nothing to upload.
pub(crate) const SAME: u16 = 32;
/// Its upload was listed (or sent ahead).
pub(crate) const HANDED: u16 = 64;
/// Host memory pressure (`residency::pressured`) at its write or a look.
const PRESSURE: u16 = 128;

/// How a slot came to be made ([`ready`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Route {
    /// By the texture pass.
    Pass,
    /// As its texture got its host copy (`descriptor::make_waiting`).
    HostCopy,
    /// By a draw that reads it through a table.
    Draw,
    /// By the title's own write of it.
    Title,
    /// After its upload (or the lists before it) ran.
    Flip,
    /// By a bake's publish.
    Bake,
}

const ROUTES: usize = 6;

/// The one cause a wait is given: the first of these that applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Cause {
    /// A streaming request wrote its memory after the slot's write.
    Streamed,
    /// The pass found its memory not mapped, or partly with nothing more.
    Unmapped,
    /// The pass held it back: the card had no room.
    NoRoom,
    /// The pass stopped at it: staging, commit or upload refused.
    Staging,
    /// The pass ran out of time or bytes before it.
    Budget,
    /// Its upload was listed; the wait ended when that ran.
    Upload,
    /// It waited for the lists sent before it.
    ListsBefore,
    /// Its texture had no host copy until its first use.
    NoCopy,
    /// The host refused or put off its host copy, or its placed texture
    /// was not made.
    Refused,
    /// Nothing held it that the code saw: it waited for the pass or a draw
    /// to look at it (or the pass found its bytes there already).
    Look,
    Other,
}

const CAUSES: usize = 11;
const CAUSE_NAMES: [&str; CAUSES] = [
    "streamed after the write",
    "memory not mapped",
    "card without room",
    "staging or commit refused",
    "pass out of time or bytes",
    "upload listed, until it ran",
    "lists sent before",
    "no host copy until first use",
    "host copy refused or put off",
    "not looked at",
    "other",
];

fn cause_of(began: Began, saw: u16, streamed: bool) -> Cause {
    if streamed {
        Cause::Streamed
    } else if saw & (UNMAPPED | PARTLY) != 0 {
        Cause::Unmapped
    } else if saw & NO_ROOM != 0 {
        Cause::NoRoom
    } else if saw & STAGING != 0 {
        Cause::Staging
    } else if saw & BUDGET != 0 {
        Cause::Budget
    } else if saw & HANDED != 0 || began == Began::Upload {
        Cause::Upload
    } else if began == Began::ListsBefore {
        Cause::ListsBefore
    } else if began == Began::NoCopy {
        Cause::NoCopy
    } else if matches!(began, Began::Refused | Began::PlacedNotMade) {
        Cause::Refused
    } else if saw & SAME != 0 || began == Began::Placed {
        Cause::Look
    } else {
        Cause::Other
    }
}

/// A slot noted: its record, when (ms), when its upload was handed off.
#[derive(Clone, Copy, Debug)]
struct Wait {
    key: u64,
    at: u32,
    handed: Option<u32>,
    began: Began,
    saw: u16,
}

/// A wait that ended: its cause, ms, the part to the hand-off and after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Done {
    cause: Cause,
    wait: u32,
    handed: Option<(u32, u32)>,
    pressure: bool,
}

/// Slots noted at most ([`SHARDS`] of a sixteenth each).
const MOST_WAITING: usize = 1 << 18;
/// Ended waits kept a period at most (each shard a sixteenth).
const MOST_DONE: usize = 1 << 18;
/// A slot noted this long (ms) is let go.
const GIVE_UP_MS: u32 = 300_000;
const SHARDS: usize = 16;
const HINT_BITS: u32 = 16;

#[derive(Default)]
struct Shard {
    waiting: HashMap<(usize, u32), Wait>,
    done: Vec<Done>,
    /// Ended waits past [`MOST_DONE`] this period.
    lost: u64,
}

/// The book: slots noted, by shard; per place of [`HINT_BITS`] how many
/// noted slots hash there (read with no lock); the period's counts.
struct Book {
    shards: Box<[Mutex<Shard>]>,
    hints: Box<[AtomicU32]>,
    written: [AtomicU64; SITES],
    overwritten: AtomicU64,
    dropped: AtomicU64,
    given_up: AtomicU64,
    routes: [AtomicU64; ROUTES],
    /// Made ready from a later record than the one noted.
    other_record: AtomicU64,
    /// Table slots a draw reads that showed a stand-in.
    drew: AtomicU64,
}

fn place(heap: usize, index: u32) -> usize {
    let h = (heap as u64 ^ u64::from(index).wrapping_mul(0x0100_0000_01b3)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (h >> (64 - HINT_BITS)) as usize
}

impl Book {
    fn new() -> Book {
        Book {
            shards: (0..SHARDS).map(|_| Mutex::new(Shard::default())).collect(),
            hints: (0..1usize << HINT_BITS).map(|_| AtomicU32::new(0)).collect(),
            written: [const { AtomicU64::new(0) }; SITES],
            overwritten: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            given_up: AtomicU64::new(0),
            routes: [const { AtomicU64::new(0) }; ROUTES],
            other_record: AtomicU64::new(0),
            drew: AtomicU64::new(0),
        }
    }

    fn shard(&self, place: usize) -> std::sync::MutexGuard<'_, Shard> {
        self.shards[place % SHARDS].lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether a slot hashing to `place` may be noted (no lock).
    fn maybe(&self, place: usize) -> bool {
        self.hints[place].load(Relaxed) != 0
    }

    fn written(&self, heap: usize, index: u32, key: u64, began: Began, now: u32, pressure: bool) {
        self.written[began.site()].fetch_add(1, Relaxed);
        let p = place(heap, index);
        let pressure = if pressure { PRESSURE } else { 0 };
        let mut shard = self.shard(p);
        if let Some(w) = shard.waiting.get_mut(&(heap, index)) {
            if w.key == key {
                // The same record again (shown after its upload where it
                // waited as later): the wait goes on from its first write.
                w.saw |= pressure;
                if began == Began::Upload {
                    w.saw |= HANDED;
                    w.handed.get_or_insert(now);
                }
                return;
            }
            self.overwritten.fetch_add(1, Relaxed);
            *w = Wait { key, at: now, handed: None, began, saw: pressure };
            return;
        }
        if shard.waiting.len() >= MOST_WAITING / SHARDS {
            // The oldest eighth let go.
            let mut aged: Vec<(u32, (usize, u32))> = shard.waiting.iter().map(|(&slot, w)| (w.at, slot)).collect();
            let cut = aged.len() / 8;
            aged.select_nth_unstable(cut);
            for &(_, slot) in &aged[..=cut] {
                shard.waiting.remove(&slot);
                self.hints[place(slot.0, slot.1)].fetch_sub(1, Relaxed);
            }
            self.dropped.fetch_add(cut as u64 + 1, Relaxed);
        }
        shard.waiting.insert((heap, index), Wait { key, at: now, handed: None, began, saw: pressure });
        self.hints[p].fetch_add(1, Relaxed);
    }

    fn saw(&self, heap: usize, index: u32, what: u16, now: u32, pressure: bool) {
        let p = place(heap, index);
        if !self.maybe(p) {
            return;
        }
        if let Some(w) = self.shard(p).waiting.get_mut(&(heap, index)) {
            w.saw |= what | if pressure { PRESSURE } else { 0 };
            if what & HANDED != 0 {
                w.handed.get_or_insert(now);
            }
        }
    }

    /// The slot is made from the record `key`: its wait ends. `mark`: the
    /// newest streaming write over its memory (ms), asked only of a noted
    /// slot.
    #[allow(clippy::too_many_arguments)]
    fn ready(&self, heap: usize, index: u32, key: u64, route: Route, now: u32, pressure: bool, mark: impl FnOnce() -> Option<u32>) {
        let p = place(heap, index);
        if !self.maybe(p) {
            return;
        }
        let mut shard = self.shard(p);
        let Some(w) = shard.waiting.remove(&(heap, index)) else {
            return;
        };
        self.hints[p].fetch_sub(1, Relaxed);
        if w.key != key {
            self.other_record.fetch_add(1, Relaxed);
        }
        self.routes[route as usize].fetch_add(1, Relaxed);
        let streamed = mark().is_some_and(|ms| ms > w.at);
        let done = Done {
            cause: cause_of(w.began, w.saw, streamed),
            wait: now.saturating_sub(w.at),
            handed: w.handed.map(|h| (h.saturating_sub(w.at), now.saturating_sub(h))),
            pressure: pressure || w.saw & PRESSURE != 0,
        };
        if shard.done.len() < MOST_DONE / SHARDS {
            shard.done.push(done);
        } else {
            shard.lost += 1;
        }
    }

    /// The slot is written with no view, or let go: its wait ends unmade.
    fn gone(&self, heap: usize, index: u32) {
        let p = place(heap, index);
        if !self.maybe(p) {
            return;
        }
        if self.shard(p).waiting.remove(&(heap, index)).is_some() {
            self.hints[p].fetch_sub(1, Relaxed);
            self.overwritten.fetch_add(1, Relaxed);
        }
    }

    /// The period's figures; slots noted for [`GIVE_UP_MS`] are let go.
    fn take(&self, now: u32) -> Report {
        let mut done = Vec::new();
        let mut lost = 0;
        let (mut waiting, mut oldest) = (0u64, 0u32);
        for shard in self.shards.iter() {
            let mut shard = shard.lock().unwrap_or_else(|e| e.into_inner());
            done.append(&mut shard.done);
            lost += std::mem::take(&mut shard.lost);
            let before = shard.waiting.len();
            shard.waiting.retain(|&(h, i), w| {
                let keep = now.saturating_sub(w.at) < GIVE_UP_MS;
                if !keep {
                    self.hints[place(h, i)].fetch_sub(1, Relaxed);
                }
                keep
            });
            self.given_up.fetch_add((before - shard.waiting.len()) as u64, Relaxed);
            waiting += shard.waiting.len() as u64;
            oldest = shard.waiting.values().map(|w| now.saturating_sub(w.at)).fold(oldest, u32::max);
        }
        let take = |a: &AtomicU64| a.swap(0, Relaxed);
        let count = done.len() as u64 + lost;
        let mut all: Vec<u32> = done.iter().map(|d| d.wait).collect();
        let most = all.iter().copied().max().unwrap_or(0);
        let mut by_cause = [Spread::default(); CAUSES];
        for (c, s) in by_cause.iter_mut().enumerate() {
            let mut kept: Vec<u32> = done.iter().filter(|d| d.cause as usize == c).map(|d| d.wait).collect();
            let most = kept.iter().copied().max().unwrap_or(0);
            *s = spread(kept.len() as u64, &mut kept, u64::from(most));
        }
        let mut to_hand: Vec<u32> = done.iter().filter_map(|d| d.handed.map(|h| h.0)).collect();
        let mut after_hand: Vec<u32> = done.iter().filter_map(|d| d.handed.map(|h| h.1)).collect();
        Report {
            written: self.written.each_ref().map(take),
            ready: spread(count, &mut all, u64::from(most)),
            routes: self.routes.each_ref().map(take),
            other_record: take(&self.other_record),
            waiting,
            oldest_ms: oldest,
            overwritten: take(&self.overwritten),
            dropped: take(&self.dropped),
            given_up: take(&self.given_up),
            drew: take(&self.drew),
            by_cause,
            to_hand: spread(to_hand.len() as u64, &mut to_hand, 0),
            after_hand: spread(after_hand.len() as u64, &mut after_hand, 0),
            pressured: done.iter().filter(|d| d.pressure).count() as u64,
        }
    }
}

/// A period's figures ([`Book::take`]); waits in ms.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Report {
    written: [u64; SITES],
    ready: Spread,
    routes: [u64; ROUTES],
    other_record: u64,
    waiting: u64,
    oldest_ms: u32,
    overwritten: u64,
    dropped: u64,
    given_up: u64,
    drew: u64,
    by_cause: [Spread; CAUSES],
    to_hand: Spread,
    after_hand: Spread,
    pressured: u64,
}

impl Report {
    /// The two lines; `secs` the period, `marked` title slots a shader
    /// marked since they showed the neutral texture (`noneutral`, asked
    /// every 600 frames), `pressure` whether host memory pressure is on now.
    fn lines(&self, secs: f64, marked: u64, pressure: bool) -> (String, String) {
        use std::fmt::Write as _;
        let w = &self.written;
        let r = &self.ready;
        let first = format!(
            "stand-ins (DARNER_STREAM_STAGES): last {secs:.1} s; texture slots written with a stand-in {} ({:?} by site: later, at once, shown after, new later); \
             made ready {}, waited median {} ms, p90 {}, longest {}; {:?} by route (texture pass, host copy made, draw, title write, after upload, bake), \
             {} from a later record; still waiting {}, the oldest {:.1} s; overwritten or emptied before ready {}, let go at the cap {}, given up after {} s {}; \
             draws that read a stand-in {} ({:.1} a second; title slots marked by a shader since: {}); host memory pressure {}",
            w.iter().sum::<u64>(),
            w,
            r.n,
            r.p50,
            r.p90,
            r.most,
            self.routes,
            self.other_record,
            self.waiting,
            f64::from(self.oldest_ms) / 1e3,
            self.overwritten,
            self.dropped,
            GIVE_UP_MS / 1000,
            self.given_up,
            self.drew,
            self.drew as f64 / secs.max(1e-3),
            marked,
            if pressure { "on" } else { "off" },
        );
        let mut second = format!("stand-in waits by cause (DARNER_STREAM_STAGES): last {secs:.1} s;");
        for (name, s) in CAUSE_NAMES.iter().zip(&self.by_cause) {
            let _ = write!(second, " {name} {} (median {} ms, p90 {}, longest {});", s.n, s.p50, s.p90, s.most);
        }
        let _ = write!(
            second,
            " of the waits with an upload handed off {}, to the hand-off median {} ms (p90 {}), from it median {} ms (p90 {}); with host memory pressure during the wait {}",
            self.to_hand.n, self.to_hand.p50, self.to_hand.p90, self.after_hand.p50, self.after_hand.p90, self.pressured
        );
        (first, second)
    }
}

static BOOK: OnceLock<Book> = OnceLock::new();

/// The book, made at the first note.
fn book() -> &'static Book {
    BOOK.get_or_init(Book::new)
}

#[cfg(windows)]
fn pressured() -> bool {
    crate::residency::pressured()
}

#[cfg(not(windows))]
fn pressured() -> bool {
    false
}

/// Title slot `index` of host heap `heap` was written with the record `key`
/// whose texture is not ready (a stand-in shows).
pub(crate) fn written(heap: usize, index: u32, key: u64, began: Began) {
    if super::on() {
        book().written(heap, index, key, began, super::now_ms(), pressured());
    }
}

/// The texture pass found `what` of slot `index` (if it is noted).
pub(crate) fn saw(heap: usize, index: u32, what: u16) {
    if super::on()
        && let Some(book) = BOOK.get()
    {
        book.saw(heap, index, what, super::now_ms(), pressured());
    }
}

/// Slot `index` is made from the record `key` by `route`; `memory` its
/// texture's memory (address, bytes), asked only of a noted slot.
pub(crate) fn ready(heap: usize, index: u32, key: u64, route: Route, memory: impl FnOnce() -> Option<(u64, u64)>) {
    if super::on()
        && let Some(book) = BOOK.get()
    {
        book.ready(heap, index, key, route, super::now_ms(), pressured(), || {
            memory().and_then(|(at, len)| super::newest_mark(at, len))
        });
    }
}

/// Slot `index` is written with no view of ours: a noted wait ends unmade.
pub(crate) fn gone(heap: usize, index: u32) {
    if super::on()
        && let Some(book) = BOOK.get()
    {
        book.gone(heap, index);
    }
}

/// A draw read a table slot that showed a stand-in.
pub(crate) fn drew() {
    if super::on() {
        book().drew.fetch_add(1, Relaxed);
    }
}

thread_local! {
    /// This thread makes the slots that waited for a host copy
    /// (`descriptor::make_waiting`): [`Route::HostCopy`].
    static HOST_COPY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// While it lives, slots this thread makes are made as their texture got
/// its host copy (`None` with the switch off).
pub(crate) struct HostCopying(bool);

pub(crate) fn host_copying() -> Option<HostCopying> {
    super::on().then(|| HostCopying(HOST_COPY.replace(true)))
}

impl Drop for HostCopying {
    fn drop(&mut self) {
        HOST_COPY.set(self.0);
    }
}

/// The route of a make by this thread that is not a flip or a bake:
/// `in_pass` the texture pass's thread, `for_draw` asked for a draw.
pub(crate) fn route(in_pass: bool, for_draw: bool) -> Route {
    if in_pass {
        Route::Pass
    } else if HOST_COPY.get() {
        Route::HostCopy
    } else if for_draw {
        Route::Draw
    } else {
        Route::Title
    }
}

/// The memory a texture view reads (address, bytes), for the marks.
#[cfg(windows)]
pub(crate) fn view_memory(view: &crate::descriptor::View) -> Option<(u64, u64)> {
    use crate::descriptor::View;
    match view {
        View::Placed(false, resource, desc) => {
            let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            (address != 0).then(|| crate::resource::placed_bytes(resource).map(|len| (address, len))).flatten()
        }
        View::Shader(r, _) if *r != 0 => crate::texture::title_span(*r as crate::object::This, 0),
        _ => None,
    }
}

/// Every 5 s, after the stage line: the two lines.
pub(super) fn line(secs: f64) {
    let Some(book) = BOOK.get() else {
        return;
    };
    let report = book.take(super::now_ms());
    #[cfg(windows)]
    let marked = {
        static LAST: AtomicU64 = AtomicU64::new(0);
        let now = crate::descriptor::noneutral::COUNTS.neutral_marked.load(Relaxed);
        now.saturating_sub(LAST.swap(now, Relaxed))
    };
    #[cfg(not(windows))]
    let marked = 0;
    let (first, second) = report.lines(secs, marked, pressured());
    tracing::info!("{first}");
    tracing::info!("{second}");
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAP: usize = 0x1000;

    #[test]
    fn a_slot_made_ready_later_gives_its_wait_and_cause() {
        let book = Book::new();
        book.written(HEAP, 7, 0xaa, Began::Placed, 1000, false);
        book.saw(HEAP, 7, NO_ROOM, 1100, false);
        // Another slot that is not noted: nothing.
        book.ready(HEAP, 8, 0xbb, Route::Pass, 1200, false, || panic!("not asked of a slot not noted"));
        book.ready(HEAP, 7, 0xaa, Route::Pass, 1400, false, || None);
        let r = book.take(1500);
        assert_eq!(r.written, [1, 0, 0, 0]);
        assert_eq!(r.ready, Spread { n: 1, p50: 400, p90: 400, most: 400 });
        assert_eq!(r.by_cause[Cause::NoRoom as usize].n, 1);
        assert_eq!(r.routes, [1, 0, 0, 0, 0, 0]);
        assert_eq!((r.waiting, r.overwritten, r.other_record), (0, 0, 0));
        // Taken once.
        assert_eq!(book.take(1600).ready.n, 0);
        assert!(book.hints.iter().all(|h| h.load(Relaxed) == 0));
    }

    #[test]
    fn a_stream_write_after_the_slot_write_comes_first() {
        let book = Book::new();
        book.written(HEAP, 1, 1, Began::Placed, 1000, false);
        book.saw(HEAP, 1, NO_ROOM, 1100, false);
        book.ready(HEAP, 1, 1, Route::Pass, 1300, false, || Some(1200));
        // A mark from before the write is not.
        book.written(HEAP, 2, 2, Began::NoCopy, 1000, false);
        book.ready(HEAP, 2, 2, Route::HostCopy, 1050, false, || Some(900));
        let r = book.take(2000);
        assert_eq!(r.by_cause[Cause::Streamed as usize].n, 1);
        assert_eq!(r.by_cause[Cause::NoCopy as usize], Spread { n: 1, p50: 50, p90: 50, most: 50 });
    }

    #[test]
    fn the_upload_splits_the_wait_at_its_hand_off() {
        let book = Book::new();
        book.written(HEAP, 3, 9, Began::Placed, 1000, false);
        // Shown after its upload: the same record, the wait goes on.
        book.written(HEAP, 3, 9, Began::Upload, 1300, true);
        book.ready(HEAP, 3, 9, Route::Flip, 1350, false, || None);
        let r = book.take(1400);
        assert_eq!(r.written, [1, 0, 1, 0]);
        assert_eq!(r.by_cause[Cause::Upload as usize], Spread { n: 1, p50: 350, p90: 350, most: 350 });
        assert_eq!((r.to_hand.p50, r.after_hand.p50), (300, 50));
        assert_eq!(r.pressured, 1);
    }

    #[test]
    fn a_slot_overwritten_before_ready_starts_again() {
        let book = Book::new();
        book.written(HEAP, 4, 1, Began::Refused, 1000, false);
        book.written(HEAP, 4, 2, Began::Placed, 1500, false);
        book.ready(HEAP, 4, 2, Route::Draw, 1600, false, || None);
        book.written(HEAP, 5, 3, Began::Placed, 1000, false);
        book.gone(HEAP, 5);
        // Made from a later record than the one noted: counted ready.
        book.written(HEAP, 6, 4, Began::ListsBefore, 1000, false);
        book.ready(HEAP, 6, 5, Route::Title, 1010, false, || None);
        let r = book.take(2000);
        assert_eq!(r.overwritten, 2);
        assert_eq!(r.other_record, 1);
        assert_eq!(r.ready.n, 2);
        assert_eq!(r.by_cause[Cause::Look as usize], Spread { n: 1, p50: 100, p90: 100, most: 100 });
        assert_eq!(r.by_cause[Cause::ListsBefore as usize].n, 1);
        assert_eq!(r.waiting, 0);
    }

    #[test]
    fn the_cap_lets_the_oldest_go_and_old_waits_are_given_up() {
        let book = Book::new();
        let per_shard = MOST_WAITING / SHARDS;
        // Slots of one shard: more than it holds.
        let mut indices = (0..u32::MAX).filter(|&i| place(HEAP, i).is_multiple_of(SHARDS));
        for (n, index) in indices.by_ref().take(per_shard + 1).enumerate() {
            book.written(HEAP, index, 1, Began::Placed, n as u32, false);
        }
        let r = book.take(per_shard as u32 + 1);
        assert!(r.dropped >= (per_shard / 8) as u64, "{r:?}");
        assert_eq!(r.waiting + r.dropped, per_shard as u64 + 1);
        assert_eq!(r.oldest_ms as u64, per_shard as u64 + 1 - r.dropped);
        let hinted: u64 = book.hints.iter().map(|h| u64::from(h.load(Relaxed))).sum();
        assert_eq!(hinted, r.waiting);
        // All given up after their time.
        let r = book.take(GIVE_UP_MS + per_shard as u32 + 1);
        assert_eq!((r.waiting, r.given_up), (0, hinted));
        assert!(book.hints.iter().all(|h| h.load(Relaxed) == 0));
    }

    #[test]
    fn the_causes_follow_their_order() {
        assert_eq!(cause_of(Began::Upload, UNMAPPED | HANDED, false), Cause::Unmapped);
        assert_eq!(cause_of(Began::Placed, BUDGET | HANDED, false), Cause::Budget);
        assert_eq!(cause_of(Began::Placed, HANDED, false), Cause::Upload);
        assert_eq!(cause_of(Began::PlacedNotMade, 0, false), Cause::Refused);
        assert_eq!(cause_of(Began::NotAllowed, SAME, false), Cause::Look);
        assert_eq!(cause_of(Began::NotAllowed, PRESSURE, false), Cause::Other);
        assert_eq!(cause_of(Began::NotAllowed, 0, true), Cause::Streamed);
    }

    #[test]
    fn the_lines_name_every_cause() {
        let book = Book::new();
        book.written(HEAP, 1, 1, Began::Placed, 0, false);
        book.drew.fetch_add(10, Relaxed);
        let (first, second) = book.take(2000).lines(5.0, 3, true);
        assert!(first.starts_with("stand-ins (DARNER_STREAM_STAGES): last 5.0 s; texture slots written with a stand-in 1 ([1, 0, 0, 0]"), "{first}");
        assert!(first.contains("still waiting 1, the oldest 2.0 s"), "{first}");
        assert!(first.contains("draws that read a stand-in 10 (2.0 a second; title slots marked by a shader since: 3); host memory pressure on"), "{first}");
        for name in CAUSE_NAMES {
            assert!(second.contains(name), "{second}");
        }
    }
}
