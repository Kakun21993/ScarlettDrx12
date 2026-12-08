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
//! "Pass out of time or bytes" is given only where that word held the wait
//! longer than any other ([`budget_held_longest`]): most waits it is said of
//! are put off a frame and then held by something else. The count the sticky
//! bit alone would give is printed beside it.
//!
//! Every 5 s, after the stage line, four lines: `stand-ins
//! (DARNER_STREAM_STAGES)`, `stand-in waits by cause`, `stand-in long
//! waits` and `stand-ins still waiting`; with `DARNER_SAMPLED_MARKS=1` a
//! fifth, what the shader marks said of the slots shown the neutral texture.
//!
//! The long waits are those that ended after more than [`LONG_MS`]: by cause, how
//! many a draw read, and the longest [`LONG_EXAMPLES`] with their stages in
//! ms from the write ([`Long`]): when the pass first took the slot
//! ([`took`]), its first and last word, the stream mark, the upload listed,
//! the list carrying the slot's flip submitted ([`flip_handed`]), a flip
//! taken but not made ([`flip_missed`]), made ready (and by what route).
//!
//! The slots waiting over 10 s are classed when the third line is made, by
//! what their host heap knows of each then ([`SlotState`], a slot's lock at
//! a time, the book's let go): the record changed (the book missed it), made
//! from the record by a route it does not hook, made from it but showing the
//! neutral texture (a failed make counted as made), or truly waiting; and of
//! these, whether the texture queue holds them, their span is in `Spans`, a
//! draw's table read them lately, a flip is pending. A wait also ends when
//! the slot's record is replaced by a view that is no texture, or copied
//! into a slot a draw's table reads (never mirrored).
//!
//! The third is for the slots no route makes (first route passes at 1440p:
//! the waits that end are short, a median of 12-29 ms, but 500-1,200 slots
//! wait at any moment and the oldest for the whole run, while draws read a
//! stand-in about 500 times a second whatever the pass's budget): their
//! ages, and of those waiting over 10 s what is known of them (the site, the
//! pass's last word on them, a stream mark over their memory before or after
//! the write or none, the view's kind as written, [`What`]) and how many a
//! draw read in the period. A draw's read is tied to a noted slot where a
//! draw's table copies the title's slot ([`reading`], the table lies inside
//! the host's copy of the heap); reads of slots shaders pick by index are not
//! seen. Up to [`EXAMPLES`] of the oldest read ones are named.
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

/// The pass's last word on a slot ([`Wait::last`]): 0 never seen, else the
/// place of the [`saw`] bit plus one.
const LASTS: usize = 8;
const LAST_NAMES: [&str; LASTS] = [
    "never seen",
    "memory not mapped",
    "partly mapped with nothing more",
    "held for room",
    "staging refused",
    "out of time or bytes",
    "bytes there already",
    "upload listed",
];

fn last_of(what: u16) -> u8 {
    let what = what & !PRESSURE;
    if what == 0 { 0 } else { (15 - what.leading_zeros() as u8).min(LASTS as u8 - 2) + 1 }
}

/// What the view was as written: placed memory or a texture object, with a
/// host copy or not; other (none of these).
pub(crate) const KIND_OTHER: u8 = 0;
pub(crate) const KIND_PLACED: u8 = 1;
pub(crate) const KIND_PLACED_COPY: u8 = 2;
pub(crate) const KIND_OBJECT: u8 = 3;
pub(crate) const KIND_OBJECT_COPY: u8 = 4;
const KINDS: usize = 5;
const KIND_NAMES: [&str; KINDS] = ["other", "placed without host copy", "placed with one", "object without host copy", "object with one"];

/// The view of a noted slot, as written ([`what_of`]): its kind, the memory
/// it reads (for the marks), the texture's bytes and shape.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct What {
    pub(crate) kind: u8,
    pub(crate) memory: Option<(u64, u64)>,
    pub(crate) bytes: u64,
    pub(crate) width: u64,
    pub(crate) height: u32,
    pub(crate) depth: u16,
    pub(crate) levels: u16,
    pub(crate) dimension: u32,
    pub(crate) format: u32,
}

/// What a draw's read of a stand-in showed ([`drew`]): of a texture slot
/// the neutral texture, a tiny copy, a zero copy, null; or a view that is no
/// texture to sample (the title's null view, a target, ...), any stand-in.
pub(crate) const SHOWN_NEUTRAL: usize = 0;
pub(crate) const SHOWN_TINY: usize = 1;
pub(crate) const SHOWN_ZERO: usize = 2;
pub(crate) const SHOWN_NULL: usize = 3;
pub(crate) const SHOWN_NOT_TEXTURE: usize = 4;
const SHOWN: usize = 5;

/// Examples of the oldest waiting slots a draw read, a line at most.
const EXAMPLES: usize = 6;
/// Waiting longer than this (ms) is stuck for the third line.
const STUCK_MS: u32 = 10_000;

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

/// `budget_held`: the pass's "out of time or bytes" is the word that held
/// the wait longest ([`budget_held_longest`]); with `true` for any wait it
/// was said of, the sticky bit alone decides, as before.
fn cause_of(began: Began, saw: u16, streamed: bool, budget_held: bool) -> Cause {
    if streamed {
        Cause::Streamed
    } else if saw & (UNMAPPED | PARTLY) != 0 {
        Cause::Unmapped
    } else if saw & NO_ROOM != 0 {
        Cause::NoRoom
    } else if saw & STAGING != 0 {
        Cause::Staging
    } else if saw & BUDGET != 0 && budget_held {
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

/// Whether the pass's "out of time or bytes" held the wait longer than any
/// other word ([`Wait::held`]; a tie counts for it). Most waits it was said
/// of were put off a frame and then held by another word.
fn budget_held_longest(held: &[u32; LASTS]) -> bool {
    let budget = held[usize::from(last_of(BUDGET))];
    budget > 0 && held.iter().all(|&ms| ms <= budget)
}

/// A slot noted: its record, when (ms), when its upload was handed off,
/// the pass's last word ([`last_of`]), draws' reads this period, its view.
/// For the long waits ([`Long`]), all in ms: when the pass first took it
/// and how often, its first word and when, when its last word came and how
/// many words, when the list with its flip was submitted (or its upload
/// sent ahead ran) and when a flip of it was not made (the newest, and how
/// many), draws' reads of the whole wait, pressure at the write. `held`: ms
/// under each of the pass's words ([`LAST_NAMES`]): the time between two
/// words belongs to the earlier one ([`Wait::hold`]); `state_at` when the
/// current word began.
#[derive(Clone, Copy, Debug)]
struct Wait {
    key: u64,
    at: u32,
    handed: Option<u32>,
    began: Began,
    saw: u16,
    last: u8,
    reads: u32,
    what: What,
    took: Option<u32>,
    takes: u16,
    first: Option<(u32, u8)>,
    last_at: u32,
    looks: u16,
    submitted: Option<u32>,
    missed: Option<u32>,
    misses: u16,
    reads_all: u32,
    pressure_at_write: bool,
    held: [u32; LASTS],
    state_at: u32,
}

impl Wait {
    /// The time since the current word began to it; `last` the word from
    /// `now` (a clock that steps back adds nothing).
    fn hold(&mut self, now: u32, last: u8) {
        let word = usize::from(self.last).min(LASTS - 1);
        self.held[word] = self.held[word].saturating_add(now.saturating_sub(self.state_at));
        self.state_at = self.state_at.max(now);
        self.last = last;
    }

    fn new(key: u64, at: u32, began: Began, saw: u16, what: What) -> Wait {
        // (Shown after its upload: the pass listed it.)
        let last = if began == Began::Upload { last_of(HANDED) } else { 0 };
        Wait {
            key,
            at,
            handed: None,
            began,
            saw,
            last,
            reads: 0,
            what,
            took: None,
            takes: 0,
            first: None,
            last_at: at,
            looks: 0,
            submitted: None,
            missed: None,
            misses: 0,
            reads_all: 0,
            pressure_at_write: saw & PRESSURE != 0,
            held: [0; LASTS],
            state_at: at,
        }
    }
}

/// A wait that ended after more than [`LONG_MS`] ([`Book::ready`]): times
/// in ms from the slot's write ([`Wait`] says what each is); `mark` the
/// newest stream mark over its memory against the write
/// ([`MARK_BEFORE`] ...) and how far from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Long {
    index: u32,
    cause: Cause,
    route: Route,
    wait: u32,
    took: Option<u32>,
    takes: u16,
    first: Option<(u32, u8)>,
    last: Option<(u32, u8)>,
    looks: u16,
    mark: usize,
    mark_ms: u32,
    handed: Option<u32>,
    submitted: Option<u32>,
    missed: Option<u32>,
    misses: u16,
    what: What,
    reads: u32,
    pressure: (bool, bool),
}

/// A wait longer than this (ms) is a long one ([`Long`]).
const LONG_MS: u32 = 1_000;
/// Long waits named a line at most (and kept a shard).
const LONG_EXAMPLES: usize = 8;

/// What is known now of a slot waiting over [`STUCK_MS`], asked of its host
/// heap when the line is made (`descriptor::stand_states`), each slot's lock
/// alone: the record the title slot holds (0: none), the record the host
/// slot is made from, whether it shows the neutral texture; in the texture
/// queue, its span in `Spans`, a draw table's lately, a flip pending.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SlotState {
    pub(crate) record: u64,
    pub(crate) made: u64,
    pub(crate) neutral: bool,
    pub(crate) queued: bool,
    pub(crate) spanned: bool,
    pub(crate) tabled: bool,
    pub(crate) flip: bool,
}

/// What a stuck slot is ([`class_of`]): its record changed since it was
/// noted (the measurement missed the change); made from it by a route the
/// book does not hook; made from it but showing the neutral texture (a
/// make that failed counted as made, `DARNER_NO_NEUTRAL=0`); truly waiting;
/// its heap gone.
const CLASS_CHANGED: usize = 0;
const CLASS_OTHER_WAY: usize = 1;
const CLASS_NEUTRAL: usize = 2;
const CLASS_WAITING: usize = 3;
const CLASS_HEAP_GONE: usize = 4;
const CLASSES: usize = 5;

fn class_of(noted: u64, state: Option<&SlotState>) -> usize {
    match state {
        None => CLASS_HEAP_GONE,
        Some(s) if s.record != noted => CLASS_CHANGED,
        Some(s) if s.made == noted && s.neutral => CLASS_NEUTRAL,
        Some(s) if s.made == noted => CLASS_OTHER_WAY,
        Some(_) => CLASS_WAITING,
    }
}

/// A wait that ended: its cause, ms, the part to the hand-off and after it;
/// `sticky_budget`: the cause by the sticky bit (as before) would be "pass
/// out of time or bytes".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Done {
    cause: Cause,
    wait: u32,
    handed: Option<(u32, u32)>,
    pressure: bool,
    sticky_budget: bool,
}

/// Slots noted at most ([`SHARDS`] of a sixteenth each; about 190 bytes a
/// slot).
const MOST_WAITING: usize = 1 << 16;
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
    /// The period's long waits: by cause, how many a draw read, the
    /// longest [`LONG_EXAMPLES`] ([`keep_longest`]).
    long_causes: [u64; CAUSES],
    long_read: u64,
    long: Vec<Long>,
}

/// Keeps `long` among the [`LONG_EXAMPLES`] longest of `kept`.
fn keep_longest(kept: &mut Vec<Long>, long: Long) {
    if kept.len() < LONG_EXAMPLES {
        kept.push(long);
    } else if let Some(least) = kept.iter_mut().min_by_key(|l| l.wait)
        && least.wait < long.wait
    {
        *least = long;
    }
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
    /// Table slots a draw reads that showed a stand-in, by what ([`drew`]).
    drew: [AtomicU64; SHOWN],
    /// Of them, the reads tied to a noted title slot ([`reading`]).
    tied: AtomicU64,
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
            drew: [const { AtomicU64::new(0) }; SHOWN],
            tied: AtomicU64::new(0),
        }
    }

    fn shard(&self, place: usize) -> std::sync::MutexGuard<'_, Shard> {
        self.shards[place % SHARDS].lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether a slot hashing to `place` may be noted (no lock).
    fn maybe(&self, place: usize) -> bool {
        self.hints[place].load(Relaxed) != 0
    }

    /// `what`: the view as written, asked only of a slot noted anew.
    #[allow(clippy::too_many_arguments)]
    fn written(&self, heap: usize, index: u32, key: u64, began: Began, now: u32, pressure: bool, what: impl FnOnce() -> What) {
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
                    w.hold(now, last_of(HANDED));
                    w.handed.get_or_insert(now);
                }
                return;
            }
            self.overwritten.fetch_add(1, Relaxed);
            *w = Wait::new(key, now, began, pressure, what());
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
        shard.waiting.insert((heap, index), Wait::new(key, now, began, pressure, what()));
        self.hints[p].fetch_add(1, Relaxed);
    }

    /// A draw read title slot `index` (through its table) while it showed a
    /// stand-in.
    fn read(&self, heap: usize, index: u32) {
        let p = place(heap, index);
        if !self.maybe(p) {
            return;
        }
        if let Some(w) = self.shard(p).waiting.get_mut(&(heap, index)) {
            w.reads = w.reads.saturating_add(1);
            w.reads_all = w.reads_all.saturating_add(1);
            self.tied.fetch_add(1, Relaxed);
        }
    }

    fn saw(&self, heap: usize, index: u32, what: u16, now: u32, pressure: bool) {
        let p = place(heap, index);
        if !self.maybe(p) {
            return;
        }
        if let Some(w) = self.shard(p).waiting.get_mut(&(heap, index)) {
            w.saw |= what | if pressure { PRESSURE } else { 0 };
            w.hold(now, last_of(what));
            w.first.get_or_insert((now, w.last));
            w.last_at = now;
            w.looks = w.looks.saturating_add(1);
            if what & HANDED != 0 {
                w.handed.get_or_insert(now);
            }
        }
    }

    /// The texture pass took slot `index` from its queue (before any word
    /// of it).
    fn took(&self, heap: usize, index: u32, now: u32) {
        let p = place(heap, index);
        if !self.maybe(p) {
            return;
        }
        if let Some(w) = self.shard(p).waiting.get_mut(&(heap, index)) {
            w.took.get_or_insert(now);
            w.takes = w.takes.saturating_add(1);
        }
    }

    /// A flip of slot `index` to the record `key`: its list was submitted
    /// (or its upload sent ahead ran); with `missed`, it was taken and the
    /// slot not made.
    fn flip(&self, heap: usize, index: u32, key: u64, missed: bool, now: u32) {
        let p = place(heap, index);
        if !self.maybe(p) {
            return;
        }
        if let Some(w) = self.shard(p).waiting.get_mut(&(heap, index))
            && w.key == key
        {
            if missed {
                w.missed = Some(now);
                w.misses = w.misses.saturating_add(1);
            } else {
                w.submitted = Some(now);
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
        let Some(mut w) = shard.waiting.remove(&(heap, index)) else {
            return;
        };
        self.hints[p].fetch_sub(1, Relaxed);
        if w.key != key {
            self.other_record.fetch_add(1, Relaxed);
        }
        self.routes[route as usize].fetch_add(1, Relaxed);
        let mark = mark();
        let streamed = mark.is_some_and(|ms| ms > w.at);
        // (The last word's time up to now.)
        w.hold(now, w.last);
        let done = Done {
            cause: cause_of(w.began, w.saw, streamed, budget_held_longest(&w.held)),
            wait: now.saturating_sub(w.at),
            handed: w.handed.map(|h| (h.saturating_sub(w.at), now.saturating_sub(h))),
            pressure: pressure || w.saw & PRESSURE != 0,
            sticky_budget: cause_of(w.began, w.saw, streamed, true) == Cause::Budget,
        };
        if done.wait > LONG_MS {
            let since = |ms: u32| ms.saturating_sub(w.at);
            let (mark, mark_ms) = match mark {
                Some(ms) if ms > w.at => (MARK_AFTER, ms - w.at),
                Some(ms) => (MARK_BEFORE, w.at - ms),
                None if w.what.memory.is_some() => (MARK_NONE, 0),
                None => (MARK_UNKNOWN, 0),
            };
            shard.long_causes[done.cause as usize] += 1;
            shard.long_read += u64::from(w.reads_all > 0);
            let long = Long {
                index,
                cause: done.cause,
                route,
                wait: done.wait,
                took: w.took.map(since),
                takes: w.takes,
                first: w.first.map(|(ms, word)| (since(ms), word)),
                last: (w.looks > 0).then(|| (since(w.last_at), w.last)),
                looks: w.looks,
                mark,
                mark_ms,
                handed: w.handed.map(since),
                submitted: w.submitted.map(since),
                missed: w.missed.map(since),
                misses: w.misses,
                what: w.what,
                reads: w.reads_all,
                pressure: (w.pressure_at_write, pressure),
            };
            keep_longest(&mut shard.long, long);
        }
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

    /// The period's figures; slots noted for [`GIVE_UP_MS`] are let go, the
    /// draws' reads of the others start again. `mark`: the newest streaming
    /// write over memory (address, bytes), ms, and `states`: what is known
    /// now of (heap, slot, noted record) ([`SlotState`], `None` if the heap
    /// is gone), both asked of the stuck slots after the locks are let go.
    fn take(
        &self,
        now: u32,
        mark: impl Fn(u64, u64) -> Option<u32>,
        states: impl FnOnce(&[(usize, u32, u64)]) -> Vec<Option<SlotState>>,
    ) -> Report {
        let mut done = Vec::new();
        let mut lost = 0;
        let (mut waiting, mut oldest) = (0u64, 0u32);
        let mut stuck = Stuck::default();
        let mut held: Vec<(usize, u32, Wait)> = Vec::new();
        let mut long = Longs::default();
        for shard in self.shards.iter() {
            let mut shard = shard.lock().unwrap_or_else(|e| e.into_inner());
            done.append(&mut shard.done);
            lost += std::mem::take(&mut shard.lost);
            for (all, n) in long.causes.iter_mut().zip(std::mem::take(&mut shard.long_causes)) {
                *all += n;
            }
            long.read += std::mem::take(&mut shard.long_read);
            long.examples.append(&mut shard.long);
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
            for (&(heap, index), w) in shard.waiting.iter_mut() {
                let age = now.saturating_sub(w.at);
                oldest = oldest.max(age);
                stuck.ages[age_bucket(age)] += 1;
                stuck.read_any += u64::from(w.reads > 0);
                if age >= STUCK_MS {
                    held.push((heap, index, *w));
                }
                w.reads = 0;
            }
        }
        // (The shards' locks let go: the slots' own, one at a time.)
        let asked: Vec<(usize, u32, u64)> = held.iter().map(|&(heap, index, w)| (heap, index, w.key)).collect();
        let known = if asked.is_empty() { Vec::new() } else { states(&asked) };
        for (n, &(_, _, w)) in held.iter().enumerate() {
            let state = known.get(n).copied().flatten();
            let class = class_of(w.key, state.as_ref());
            stuck.classes[class] += 1;
            if let (CLASS_WAITING, Some(s)) = (class, state) {
                stuck.truly[0] += u64::from(s.queued);
                stuck.truly[1] += u64::from(s.spanned);
                stuck.truly[2] += u64::from(s.tabled);
                stuck.truly[3] += u64::from(s.flip);
            }
        }
        for &(_, index, w) in &held {
            let age = now.saturating_sub(w.at);
            stuck.n += 1;
            stuck.sites[w.began.site()] += 1;
            stuck.lasts[usize::from(w.last)] += 1;
            let marked = match w.what.memory {
                Some((at, len)) => match mark(at, len) {
                    Some(ms) if ms > w.at => MARK_AFTER,
                    Some(_) => MARK_BEFORE,
                    None => MARK_NONE,
                },
                None => MARK_UNKNOWN,
            };
            stuck.marks[marked] += 1;
            stuck.kinds[usize::from(w.what.kind).min(KINDS - 1)] += 1;
            if w.reads > 0 {
                stuck.read += 1;
                stuck.reads += u64::from(w.reads);
                stuck.examples.push(Example { index, age, began: w.began, last: w.last, mark: marked, what: w.what, reads: w.reads });
            }
        }
        stuck.examples.sort_unstable_by_key(|e| std::cmp::Reverse((e.age, e.index)));
        stuck.examples.truncate(EXAMPLES);
        long.examples.sort_unstable_by_key(|l| std::cmp::Reverse((l.wait, l.index)));
        long.examples.truncate(LONG_EXAMPLES);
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
            drew: self.drew.each_ref().map(take),
            tied: take(&self.tied),
            by_cause,
            to_hand: spread(to_hand.len() as u64, &mut to_hand, 0),
            after_hand: spread(after_hand.len() as u64, &mut after_hand, 0),
            pressured: done.iter().filter(|d| d.pressure).count() as u64,
            budget_sticky: done.iter().filter(|d| d.sticky_budget).count() as u64,
            stuck,
            long,
        }
    }
}

/// The period's long waits ([`Long`]): by cause, how many a draw read
/// while they waited, the longest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Longs {
    causes: [u64; CAUSES],
    read: u64,
    examples: Vec<Long>,
}

impl Longs {
    /// The line after the waits by cause.
    fn line(&self) -> String {
        use std::fmt::Write as _;
        let n: u64 = self.causes.iter().sum();
        let mut line = format!("stand-in long waits (DARNER_STREAM_STAGES): {n} over {} s this period; by cause:", LONG_MS / 1000);
        let mut any = false;
        for (name, &c) in CAUSE_NAMES.iter().zip(&self.causes) {
            if c > 0 {
                let _ = write!(line, "{} \"{name}\" {c}", if any { "," } else { "" });
                any = true;
            }
        }
        if !any {
            line.push_str(" none");
        }
        let _ = write!(line, "; {} read by a draw while waiting; examples (longest first, ms from the write):", self.read);
        if self.examples.is_empty() {
            line.push_str(" none");
        }
        let at = |t: Option<u32>| t.map_or_else(|| "-".to_string(), |t| t.to_string());
        let word = |w: Option<(u32, u8)>| match w {
            Some((t, w)) => format!("{t} \"{}\"", LAST_NAMES[usize::from(w).min(LASTS - 1)]),
            None => "-".to_string(),
        };
        for (n, l) in self.examples.iter().enumerate() {
            let w = &l.what;
            let mark = match l.mark {
                MARK_AFTER => format!("after the write +{}", l.mark_ms),
                MARK_BEFORE => format!("before the write -{}", l.mark_ms),
                m => MARK_NAMES[m].to_string(),
            };
            let _ = write!(
                line,
                "{} slot {} \"{}\" waited {}, made by {}; pass took it first {} ({} times), first word {}, last word {} ({} words); \
                 stream mark {mark}; upload listed {}, list submitted {}, flip not made {} ({} times), made ready {}; \
                 {} {:.2} MB {}x{} levels {}; {} draw reads; pressure at write {}, at end {}",
                if n == 0 { "" } else { " |" },
                l.index,
                CAUSE_NAMES[l.cause as usize],
                l.wait,
                ROUTE_NAMES[l.route as usize],
                at(l.took),
                l.takes,
                word(l.first),
                word(l.last),
                l.looks,
                at(l.handed),
                at(l.submitted),
                at(l.missed),
                l.misses,
                l.wait,
                KIND_NAMES[usize::from(w.kind).min(KINDS - 1)],
                w.bytes as f64 / 1e6,
                w.width,
                w.height,
                w.levels,
                l.reads,
                if l.pressure.0 { "on" } else { "off" },
                if l.pressure.1 { "on" } else { "off" },
            );
        }
        line
    }
}

const ROUTE_NAMES: [&str; ROUTES] = ["texture pass", "host copy made", "draw", "title write", "after upload", "bake"];

/// The age histogram's place: under 1 s, 1-10 s, 10-60 s, over 60 s.
fn age_bucket(ms: u32) -> usize {
    match ms {
        0..1_000 => 0,
        1_000..10_000 => 1,
        10_000..60_000 => 2,
        _ => 3,
    }
}

/// A stuck slot's memory and the stream marks ([`Stuck::marks`]): the
/// newest mark before its write, after it, none on record, memory not known.
const MARK_BEFORE: usize = 0;
const MARK_AFTER: usize = 1;
const MARK_NONE: usize = 2;
const MARK_UNKNOWN: usize = 3;
const MARK_NAMES: [&str; 4] = ["before the write", "after it", "none", "memory not known"];

/// A stuck slot a draw read ([`Stuck::examples`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Example {
    index: u32,
    age: u32,
    began: Began,
    last: u8,
    mark: usize,
    what: What,
    reads: u32,
}

/// The slots still waiting ([`Book::take`]): all by age; of those waiting
/// [`STUCK_MS`] and more, by site, the pass's last word, stream mark and
/// kind, how many a draw read and how often, examples.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Stuck {
    ages: [u64; 4],
    /// Waiting slots of any age a draw read this period.
    read_any: u64,
    n: u64,
    sites: [u64; SITES],
    lasts: [u64; LASTS],
    marks: [u64; 4],
    kinds: [u64; KINDS],
    read: u64,
    reads: u64,
    examples: Vec<Example>,
    /// By [`class_of`], as known when the line is made.
    classes: [u64; CLASSES],
    /// Of the truly waiting: in the texture queue, their span in `Spans`, a
    /// draw table's lately, a flip pending.
    truly: [u64; 4],
}

/// A period's figures ([`Book::take`]); waits in ms.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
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
    drew: [u64; SHOWN],
    tied: u64,
    by_cause: [Spread; CAUSES],
    to_hand: Spread,
    after_hand: Spread,
    pressured: u64,
    /// Waits the sticky bit alone would give "pass out of time or bytes".
    budget_sticky: u64,
    stuck: Stuck,
    long: Longs,
}

impl Report {
    /// The four lines (the long waits third); `secs` the period, `marked`
    /// title slots a shader marked since they showed the neutral texture
    /// (`noneutral`, asked every 600 frames), `pressure` whether host memory
    /// pressure is on now.
    fn lines(&self, secs: f64, marked: u64, pressure: bool) -> [String; 4] {
        use std::fmt::Write as _;
        let w = &self.written;
        let r = &self.ready;
        let first = format!(
            "stand-ins (DARNER_STREAM_STAGES): last {secs:.1} s; texture slots written with a stand-in {} ({:?} by site: later, at once, shown after, new later); \
             made ready {}, waited median {} ms, p90 {}, longest {}; {:?} by route (texture pass, host copy made, draw, title write, after upload, bake), \
             {} from a later record; still waiting {}, the oldest {:.1} s; overwritten or emptied before ready {}, let go at the cap {}, given up after {} s {}; \
             draws that read a stand-in {} ({:.1} a second; {:?} by what it showed: neutral, tiny, zero, null, not a texture to sample; \
             {} of them of a noted title slot; title slots marked by a shader since: {}); host memory pressure {}",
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
            self.drew.iter().sum::<u64>(),
            self.drew.iter().sum::<u64>() as f64 / secs.max(1e-3),
            self.drew,
            self.tied,
            marked,
            if pressure { "on" } else { "off" },
        );
        let mut second = format!("stand-in waits by cause (DARNER_STREAM_STAGES): last {secs:.1} s;");
        for (c, (name, s)) in CAUSE_NAMES.iter().zip(&self.by_cause).enumerate() {
            let _ = write!(second, " {name} {} (median {} ms, p90 {}, longest {});", s.n, s.p50, s.p90, s.most);
            // (The word that held the wait longest decides it; the sticky
            // bit's count beside it, for comparison.)
            if c == Cause::Budget as usize {
                let _ = write!(second, " pass out of time or bytes by the sticky bit (as before) {};", self.budget_sticky);
            }
        }
        let _ = write!(
            second,
            " of the waits with an upload handed off {}, to the hand-off median {} ms (p90 {}), from it median {} ms (p90 {}); with host memory pressure during the wait {}",
            self.to_hand.n, self.to_hand.p50, self.to_hand.p90, self.after_hand.p50, self.after_hand.p90, self.pressured
        );
        let s = &self.stuck;
        let mut third = format!(
            "stand-ins still waiting (DARNER_STREAM_STAGES): {} slots, {:?} by age (under 1 s, 1-10 s, 10-60 s, over 60 s), {} read by a draw this period; \
             of the {} waiting over {} s: {:?} by site (later, at once, shown after, new later); {:?} by the texture pass's last word ({}); \
             {:?} by the newest stream mark over their memory ({}); {:?} by kind as written ({}); \
             now: record changed {}, made another way {}, kept neutral {}, truly waiting {} (heap gone {}); of the truly waiting \
             {} in the texture queue, {} with their span in the spans, {} a draw table's lately, {} with a flip pending; \
             {} read by a draw this period, {} reads; oldest read:",
            self.waiting,
            s.ages,
            s.read_any,
            s.n,
            STUCK_MS / 1000,
            s.sites,
            s.lasts,
            LAST_NAMES.join(", "),
            s.marks,
            MARK_NAMES.join(", "),
            s.kinds,
            KIND_NAMES.join(", "),
            s.classes[CLASS_CHANGED],
            s.classes[CLASS_OTHER_WAY],
            s.classes[CLASS_NEUTRAL],
            s.classes[CLASS_WAITING],
            s.classes[CLASS_HEAP_GONE],
            s.truly[0],
            s.truly[1],
            s.truly[2],
            s.truly[3],
            s.read,
            s.reads,
        );
        if s.examples.is_empty() {
            third.push_str(" none");
        }
        for (n, e) in s.examples.iter().enumerate() {
            let w = &e.what;
            let _ = write!(
                third,
                "{} slot {} age {:.1} s, {}, pass: {}, mark: {}, {}, {:.2} MB {}x{}x{} levels {} dimension {} format {}, {} reads",
                if n == 0 { "" } else { ";" },
                e.index,
                f64::from(e.age) / 1e3,
                SITE_NAMES[e.began.site()],
                LAST_NAMES[usize::from(e.last).min(LASTS - 1)],
                MARK_NAMES[e.mark],
                KIND_NAMES[usize::from(w.kind).min(KINDS - 1)],
                w.bytes as f64 / 1e6,
                w.width,
                w.height,
                w.depth,
                w.levels,
                w.dimension,
                w.format,
                e.reads,
            );
        }
        [first, second, self.long.line(), third]
    }
}

const SITE_NAMES: [&str; SITES] = ["later", "at once", "shown after", "new later"];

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
/// whose texture is not ready (a stand-in shows); `what` its view
/// ([`what_of`]), asked only of a slot noted anew.
pub(crate) fn written(heap: usize, index: u32, key: u64, began: Began, what: impl FnOnce() -> What) {
    if super::on() {
        book().written(heap, index, key, began, super::now_ms(), pressured(), what);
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

/// The texture pass took slot `index` from its queue (if it is noted).
pub(crate) fn took(heap: usize, index: u32) {
    if super::on()
        && let Some(book) = BOOK.get()
    {
        book.took(heap, index, super::now_ms());
    }
}

/// The list that flips slot `index` to the record `key` was submitted, or
/// the upload sent ahead it waits for ran (if it is noted).
pub(crate) fn flip_handed(heap: usize, index: u32, key: u64) {
    if super::on()
        && let Some(book) = BOOK.get()
    {
        book.flip(heap, index, key, false, super::now_ms());
    }
}

/// A flip of slot `index` to the record `key` was taken and the slot not
/// made (record changed, memory gone, the make failed).
pub(crate) fn flip_missed(heap: usize, index: u32, key: u64) {
    if super::on()
        && let Some(book) = BOOK.get()
    {
        book.flip(heap, index, key, true, super::now_ms());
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

/// A draw read a table slot that showed a stand-in, `shown` ([`SHOWN_NEUTRAL`]
/// ...); tied to the title slot this thread is [`reading`], if noted.
pub(crate) fn drew(shown: usize) {
    if !super::on() {
        return;
    }
    let book = book();
    book.drew[shown.min(SHOWN - 1)].fetch_add(1, Relaxed);
    if let Some((heap, index)) = READING.get() {
        book.read(heap, index);
    }
}

/// While it lives, a draw's table slot this thread makes copies title slot
/// `index` of host heap `heap` ([`drew`]); `None` with the switch off or
/// no title slot.
pub(crate) struct Reading(Option<(usize, u32)>);

pub(crate) fn reading(heap: usize, index: Option<u32>) -> Option<Reading> {
    (super::on() && index.is_some()).then(|| Reading(READING.replace(index.map(|i| (heap, i)))))
}

impl Drop for Reading {
    fn drop(&mut self) {
        READING.set(self.0);
    }
}

thread_local! {
    /// The title slot a draw's table slot copies ([`reading`]).
    static READING: std::cell::Cell<Option<(usize, u32)>> = const { std::cell::Cell::new(None) };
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

/// The memory a texture view reads (address, bytes), for the marks: of a
/// placed view, from its first level on, as the texture pass and `Spans`
/// take it (the whole texture named marks over levels the view does not
/// read).
#[cfg(windows)]
pub(crate) fn view_memory(view: &crate::descriptor::View) -> Option<(u64, u64)> {
    use crate::descriptor::View;
    match view {
        View::Placed(false, resource, desc) => {
            let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            let first = crate::resource::first_mip(desc);
            (address != 0).then(|| crate::resource::placed_bytes_from(resource, first).map(|len| (address, len))).flatten()
        }
        View::Shader(r, _) if *r != 0 => crate::texture::title_span(*r as crate::object::This, 0),
        _ => None,
    }
}

/// The view a noted slot was written with: its kind (and whether its
/// texture had a host copy then), memory, bytes and shape. Under the slot's
/// lock, as `unmade_why` (which takes the placed textures' lock too).
#[cfg(windows)]
pub(crate) fn what_of(view: &crate::descriptor::View) -> What {
    use crate::descriptor::View;
    use crate::object::This;
    let copy = |t: This| crate::resource::made_copy(t).is_some();
    match view {
        View::Placed(false, r, desc) => {
            let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            let made = (address != 0).then(|| crate::resource::texture_at_made(address, r)).flatten();
            What {
                kind: if made.is_some_and(copy) { KIND_PLACED_COPY } else { KIND_PLACED },
                memory: view_memory(view),
                bytes: crate::resource::placed_bytes(r).unwrap_or(0),
                // (The description's words: dimension, width, height,
                // depth and levels, format.)
                width: u64::from(r[4]) | u64::from(r[5]) << 32,
                height: r[6],
                depth: r[7] as u16,
                levels: (r[7] >> 16) as u16,
                dimension: r[0],
                format: r[8],
            }
        }
        View::Shader(r, _) if *r != 0 => {
            let this = *r as This;
            let (dimension, width, height, depth, levels, format) =
                crate::resource::texture_memory(this).map_or((0, 0, 0, 0, 0, 0), |(_, d)| d.shape());
            What {
                kind: if copy(this) { KIND_OBJECT_COPY } else { KIND_OBJECT },
                memory: view_memory(view),
                bytes: crate::resource::texture_bytes(this).unwrap_or(0),
                width,
                height,
                depth,
                levels,
                dimension,
                format,
            }
        }
        _ => What { kind: KIND_OTHER, ..What::default() },
    }
}

/// Every 5 s, after the stage line: the three lines.
pub(super) fn line(secs: f64) {
    let Some(book) = BOOK.get() else {
        return;
    };
    #[cfg(windows)]
    let states = crate::descriptor::stand_states;
    #[cfg(not(windows))]
    let states = |slots: &[(usize, u32, u64)]| vec![None; slots.len()];
    let report = book.take(super::now_ms(), super::newest_mark, states);
    // The shader marks of title slots shown the neutral texture
    // (`noneutral`, asked every 600 frames), since the last line: marked,
    // not marked, the marks could not say.
    #[cfg(windows)]
    let marks = {
        static LAST: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
        let c = &crate::descriptor::noneutral::COUNTS;
        let now = [&c.neutral_marked, &c.neutral_unmarked, &c.neutral_unknown].map(|n| n.load(Relaxed));
        [0, 1, 2].map(|i| now[i].saturating_sub(LAST[i].swap(now[i], Relaxed)))
    };
    #[cfg(not(windows))]
    let marks = [0u64; 3];
    for line in report.lines(secs, marks[0], pressured()) {
        tracing::info!("{line}");
    }
    if crate::asked_for!("DARNER_SAMPLED_MARKS") {
        tracing::info!("{}", marks_line(secs, marks));
    }
}

/// The fourth line, with `DARNER_SAMPLED_MARKS=1`: what the shader marks
/// said of the title slots shown the neutral texture ([`line`]).
fn marks_line(secs: f64, [marked, unmarked, unknown]: [u64; 3]) -> String {
    format!(
        "stand-in shader marks (DARNER_STREAM_STAGES, DARNER_SAMPLED_MARKS): last {secs:.1} s; title slots shown the neutral texture \
         that a shader marked since {marked}, not marked {unmarked}, the marks could not say {unknown} (asked every 600 frames)"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAP: usize = 0x1000;

    impl Book {
        /// [`Book::written`] of a view not known.
        fn note(&self, heap: usize, index: u32, key: u64, began: Began, now: u32, pressure: bool) {
            self.written(heap, index, key, began, now, pressure, What::default);
        }

        /// [`Book::take`] with no stream marks.
        fn taken(&self, now: u32) -> Report {
            self.take(now, |_, _| None, |slots| vec![None; slots.len()])
        }
    }

    #[test]
    fn the_ages_fall_in_their_places() {
        assert_eq!([0, 999, 1_000, 9_999, 10_000, 59_999, 60_000, u32::MAX].map(age_bucket), [0, 0, 1, 1, 2, 2, 3, 3]);
        assert_eq!([0, UNMAPPED, PARTLY, NO_ROOM, STAGING, BUDGET, SAME, HANDED, HANDED | PRESSURE].map(last_of), [0, 1, 2, 3, 4, 5, 6, 7, 7]);
    }

    #[test]
    fn the_slots_still_waiting_are_told_apart() {
        let book = Book::new();
        let what = |kind, memory| What { kind, memory, bytes: 4 << 20, width: 1024, height: 1024, depth: 1, levels: 11, dimension: 3, format: 71 };
        // Stuck: placed, the pass found its memory not mapped, read twice, a
        // stream mark after its write.
        book.written(HEAP, 1, 1, Began::Placed, 0, false, || what(KIND_PLACED, Some((0x10_0000, 4 << 20))));
        book.saw(HEAP, 1, UNMAPPED, 100, false);
        book.read(HEAP, 1);
        book.read(HEAP, 1);
        // Stuck, older, a texture object, never seen by the pass, a mark
        // before its write, not read.
        book.written(HEAP, 2, 2, Began::NoCopy, 0, false, || what(KIND_OBJECT, Some((0x20_0000, 4 << 20))));
        // Stuck, shown after its upload, memory not known, read once.
        book.written(HEAP, 3, 3, Began::Upload, 5_000, false, || what(KIND_PLACED_COPY, None));
        book.read(HEAP, 3);
        // Young: 1-10 s, read.
        book.written(HEAP, 4, 4, Began::Placed, 15_000, false, || what(KIND_PLACED, None));
        book.read(HEAP, 4);
        // A read of a slot not noted: not tied.
        book.read(HEAP, 5);
        let r = book.take(20_000, |at, _| Some(if at == 0x10_0000 { 50 } else { 0 }), |slots| vec![None; slots.len()]);
        let s = &r.stuck;
        assert_eq!(r.waiting, 4);
        assert_eq!(s.ages, [0, 1, 3, 0]);
        assert_eq!(s.read_any, 3);
        assert_eq!(s.n, 3);
        assert_eq!(s.sites, [2, 0, 1, 0]);
        assert_eq!(s.lasts, [1, 1, 0, 0, 0, 0, 0, 1]);
        assert_eq!(s.marks, [1, 1, 0, 1]);
        assert_eq!(s.kinds, [0, 1, 1, 1, 0]);
        assert_eq!((s.read, s.reads), (2, 3));
        assert_eq!(r.tied, 4);
        // The oldest read first.
        let named: Vec<(u32, u32, u32)> = s.examples.iter().map(|e| (e.index, e.age, e.reads)).collect();
        assert_eq!(named, [(1, 20_000, 2), (3, 15_000, 1)]);
        assert_eq!(s.examples[0].mark, MARK_AFTER);
        // The reads start again each period.
        let r = book.taken(21_000);
        assert_eq!((r.stuck.read_any, r.stuck.read, r.stuck.examples.len()), (0, 0, 0));
        assert_eq!(r.stuck.n, 3);
    }

    #[test]
    fn the_examples_are_bounded() {
        let book = Book::new();
        for index in 0..20 {
            book.note(HEAP, index, 1, Began::Placed, index, false);
            book.read(HEAP, index);
        }
        let r = book.taken(30_000);
        assert_eq!(r.stuck.read, 20);
        assert_eq!(r.stuck.examples.iter().map(|e| e.index).collect::<Vec<_>>(), [0, 1, 2, 3, 4, 5]);
        let lines = r.lines(5.0, 0, false);
        let third = &lines[3];
        assert_eq!(third.matches(" slot ").count(), EXAMPLES, "{third}");
        assert!(third.contains("oldest read: slot 0 age 30.0 s, later, pass: never seen, mark: memory not known, other, 0.00 MB 0x0x0 levels 0 dimension 0 format 0, 1 reads; slot 1 "), "{third}");
    }

    #[test]
    fn a_slot_made_ready_later_gives_its_wait_and_cause() {
        let book = Book::new();
        book.note(HEAP, 7, 0xaa, Began::Placed, 1000, false);
        book.saw(HEAP, 7, NO_ROOM, 1100, false);
        // Another slot that is not noted: nothing.
        book.ready(HEAP, 8, 0xbb, Route::Pass, 1200, false, || panic!("not asked of a slot not noted"));
        book.ready(HEAP, 7, 0xaa, Route::Pass, 1400, false, || None);
        let r = book.taken(1500);
        assert_eq!(r.written, [1, 0, 0, 0]);
        assert_eq!(r.ready, Spread { n: 1, p50: 400, p90: 400, most: 400 });
        assert_eq!(r.by_cause[Cause::NoRoom as usize].n, 1);
        assert_eq!(r.routes, [1, 0, 0, 0, 0, 0]);
        assert_eq!((r.waiting, r.overwritten, r.other_record), (0, 0, 0));
        // Taken once.
        assert_eq!(book.taken(1600).ready.n, 0);
        assert!(book.hints.iter().all(|h| h.load(Relaxed) == 0));
    }

    #[test]
    fn a_stream_write_after_the_slot_write_comes_first() {
        let book = Book::new();
        book.note(HEAP, 1, 1, Began::Placed, 1000, false);
        book.saw(HEAP, 1, NO_ROOM, 1100, false);
        book.ready(HEAP, 1, 1, Route::Pass, 1300, false, || Some(1200));
        // A mark from before the write is not.
        book.note(HEAP, 2, 2, Began::NoCopy, 1000, false);
        book.ready(HEAP, 2, 2, Route::HostCopy, 1050, false, || Some(900));
        let r = book.taken(2000);
        assert_eq!(r.by_cause[Cause::Streamed as usize].n, 1);
        assert_eq!(r.by_cause[Cause::NoCopy as usize], Spread { n: 1, p50: 50, p90: 50, most: 50 });
    }

    #[test]
    fn the_upload_splits_the_wait_at_its_hand_off() {
        let book = Book::new();
        book.note(HEAP, 3, 9, Began::Placed, 1000, false);
        // Shown after its upload: the same record, the wait goes on.
        book.note(HEAP, 3, 9, Began::Upload, 1300, true);
        book.ready(HEAP, 3, 9, Route::Flip, 1350, false, || None);
        let r = book.taken(1400);
        assert_eq!(r.written, [1, 0, 1, 0]);
        assert_eq!(r.by_cause[Cause::Upload as usize], Spread { n: 1, p50: 350, p90: 350, most: 350 });
        assert_eq!((r.to_hand.p50, r.after_hand.p50), (300, 50));
        assert_eq!(r.pressured, 1);
    }

    #[test]
    fn a_slot_overwritten_before_ready_starts_again() {
        let book = Book::new();
        book.note(HEAP, 4, 1, Began::Refused, 1000, false);
        book.note(HEAP, 4, 2, Began::Placed, 1500, false);
        book.ready(HEAP, 4, 2, Route::Draw, 1600, false, || None);
        book.note(HEAP, 5, 3, Began::Placed, 1000, false);
        book.gone(HEAP, 5);
        // Made from a later record than the one noted: counted ready.
        book.note(HEAP, 6, 4, Began::ListsBefore, 1000, false);
        book.ready(HEAP, 6, 5, Route::Title, 1010, false, || None);
        let r = book.taken(2000);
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
            book.note(HEAP, index, 1, Began::Placed, n as u32, false);
        }
        let r = book.taken(per_shard as u32 + 1);
        assert!(r.dropped >= (per_shard / 8) as u64, "{r:?}");
        assert_eq!(r.waiting + r.dropped, per_shard as u64 + 1);
        assert_eq!(r.oldest_ms as u64, per_shard as u64 + 1 - r.dropped);
        let hinted: u64 = book.hints.iter().map(|h| u64::from(h.load(Relaxed))).sum();
        assert_eq!(hinted, r.waiting);
        // All given up after their time.
        let r = book.taken(GIVE_UP_MS + per_shard as u32 + 1);
        assert_eq!((r.waiting, r.given_up), (0, hinted));
        assert!(book.hints.iter().all(|h| h.load(Relaxed) == 0));
    }

    #[test]
    fn the_causes_follow_their_order() {
        assert_eq!(cause_of(Began::Upload, UNMAPPED | HANDED, false, true), Cause::Unmapped);
        assert_eq!(cause_of(Began::Placed, BUDGET | HANDED, false, true), Cause::Budget);
        // Out of time or bytes, but another word held it longer.
        assert_eq!(cause_of(Began::Placed, BUDGET | HANDED, false, false), Cause::Upload);
        assert_eq!(cause_of(Began::Placed, BUDGET, false, false), Cause::Look);
        assert_eq!(cause_of(Began::Placed, HANDED, false, true), Cause::Upload);
        assert_eq!(cause_of(Began::PlacedNotMade, 0, false, true), Cause::Refused);
        assert_eq!(cause_of(Began::NotAllowed, SAME, false, true), Cause::Look);
        assert_eq!(cause_of(Began::NotAllowed, PRESSURE, false, true), Cause::Other);
        assert_eq!(cause_of(Began::NotAllowed, 0, true, true), Cause::Streamed);
    }

    /// The time between two words belongs to the earlier one; the last word
    /// holds until the wait ends; out of time or bytes decides only where it
    /// held longest.
    #[test]
    fn each_word_holds_the_time_until_the_next() {
        let what = What::default();
        let mut w = Wait::new(1, 1_000, Began::Placed, 0, what);
        w.hold(1_100, last_of(BUDGET));
        w.hold(1_150, last_of(UNMAPPED));
        w.hold(1_400, last_of(BUDGET));
        // A clock behind the last word adds nothing.
        w.hold(1_300, last_of(BUDGET));
        w.hold(2_000, w.last);
        assert_eq!(w.held, [100, 250, 0, 0, 0, 650, 0, 0]);
        assert_eq!(w.held.iter().sum::<u32>(), 1_000);
        assert!(budget_held_longest(&w.held));
        assert!(!budget_held_longest(&[100, 0, 0, 0, 0, 99, 0, 0]));
        assert!(budget_held_longest(&[100, 0, 0, 0, 0, 100, 0, 0]));
        assert!(!budget_held_longest(&[0; LASTS]));

        // In the book: a one-frame deferral, then held for room, is not
        // out of time; one put off over and over is. The sticky count has both.
        let book = Book::new();
        book.note(HEAP, 1, 1, Began::Placed, 1_000, false);
        book.saw(HEAP, 1, BUDGET, 1_000, false);
        book.saw(HEAP, 1, HANDED, 1_016, false);
        book.ready(HEAP, 1, 1, Route::Flip, 1_500, false, || None);
        book.note(HEAP, 2, 2, Began::Placed, 1_000, false);
        for at in [1_010, 1_026, 1_042, 1_058] {
            book.saw(HEAP, 2, BUDGET, at, false);
        }
        book.saw(HEAP, 2, HANDED, 1_400, false);
        book.ready(HEAP, 2, 2, Route::Flip, 1_420, false, || None);
        let r = book.taken(2_000);
        assert_eq!(r.by_cause[Cause::Budget as usize].n, 1);
        assert_eq!(r.by_cause[Cause::Upload as usize].n, 1);
        assert_eq!(r.budget_sticky, 2);
        let second = &r.lines(5.0, 0, false)[1];
        assert!(
            second.contains(
                " pass out of time or bytes 1 (median 420 ms, p90 420, longest 420); pass out of time or bytes by the sticky bit (as before) 2;"
            ),
            "{second}"
        );
    }

    #[test]
    fn the_stuck_slots_are_classed_by_what_is_known_now() {
        let state = |record, made, neutral| SlotState { record, made, neutral, ..SlotState::default() };
        assert_eq!(class_of(5, None), CLASS_HEAP_GONE);
        // Another record (or none) in the title slot now: before what it
        // shows is looked at.
        assert_eq!(class_of(5, Some(&state(6, 5, true))), CLASS_CHANGED);
        assert_eq!(class_of(5, Some(&state(0, 0, false))), CLASS_CHANGED);
        assert_eq!(class_of(5, Some(&state(5, 5, true))), CLASS_NEUTRAL);
        assert_eq!(class_of(5, Some(&state(5, 5, false))), CLASS_OTHER_WAY);
        assert_eq!(class_of(5, Some(&state(5, 0, true))), CLASS_WAITING);
        assert_eq!(class_of(5, Some(&state(5, 4, false))), CLASS_WAITING);

        let book = Book::new();
        for index in 0..6 {
            book.note(HEAP, index, 10 + u64::from(index), Began::Placed, 0, false);
        }
        // Young: not asked.
        book.note(HEAP, 9, 19, Began::Placed, 15_000, false);
        // The stuck ones alone are asked, with their noted records; an
        // answer short of them counts the rest as of a heap gone.
        let r = book.take(20_000, |_, _| None, |slots| {
            let mut slots = slots.to_vec();
            slots.sort_unstable();
            assert_eq!(slots, (0..6).map(|i| (HEAP, i, 10 + u64::from(i))).collect::<Vec<_>>());
            Vec::new()
        });
        assert_eq!(r.stuck.classes, [0, 0, 0, 0, 6]);
        let r = book.take(20_000, |_, _| None, |slots| {
            slots
                .iter()
                .map(|&(_, index, key)| match index {
                    0 => Some(SlotState { record: key + 1, ..SlotState::default() }),
                    1 => Some(SlotState { record: key, made: key, ..SlotState::default() }),
                    2 => Some(SlotState { record: key, made: key, neutral: true, ..SlotState::default() }),
                    3 => Some(SlotState { record: key, queued: true, spanned: true, ..SlotState::default() }),
                    4 => Some(SlotState { record: key, tabled: true, flip: true, ..SlotState::default() }),
                    _ => None,
                })
                .collect()
        });
        assert_eq!(r.stuck.classes, [1, 1, 1, 2, 1]);
        assert_eq!(r.stuck.truly, [1, 1, 1, 1]);
        let third = &r.lines(5.0, 0, false)[3];
        assert!(
            third.contains(
                "now: record changed 1, made another way 1, kept neutral 1, truly waiting 2 (heap gone 1); of the truly waiting \
                 1 in the texture queue, 1 with their span in the spans, 1 a draw table's lately, 1 with a flip pending;"
            ),
            "{third}"
        );
        assert_eq!(
            marks_line(5.0, [3, 4, 5]),
            "stand-in shader marks (DARNER_STREAM_STAGES, DARNER_SAMPLED_MARKS): last 5.0 s; title slots shown the neutral texture \
             that a shader marked since 3, not marked 4, the marks could not say 5 (asked every 600 frames)"
        );
    }

    #[test]
    fn the_long_waits_name_the_longest_with_their_stages() {
        let book = Book::new();
        // Ten long waits of nothing seen (1.1-2.0 s), one short one.
        for index in 0..10 {
            book.note(HEAP, index, 1, Began::Placed, 0, false);
            book.ready(HEAP, index, 1, Route::Pass, 1_100 + index * 100, false, || None);
        }
        book.note(HEAP, 20, 1, Began::Placed, 0, false);
        book.ready(HEAP, 20, 1, Route::Pass, 1_000, false, || None);
        // The longest: every stage.
        let what = What { kind: KIND_PLACED, memory: Some((0x10_0000, 4 << 20)), bytes: 4 << 20, width: 1024, height: 1024, depth: 1, levels: 11, dimension: 3, format: 71 };
        book.written(HEAP, 100, 7, Began::Placed, 1_000, false, || what);
        book.took(HEAP, 100, 1_100);
        book.saw(HEAP, 100, BUDGET, 1_100, false);
        book.saw(HEAP, 100, HANDED, 3_000, false);
        book.flip(HEAP, 100, 7, false, 3_010);
        // Of another record: not this wait's.
        book.flip(HEAP, 100, 8, true, 3_100);
        book.flip(HEAP, 100, 7, true, 3_500);
        book.read(HEAP, 100);
        book.ready(HEAP, 100, 7, Route::Flip, 61_000, true, || None);
        let long = book.taken(62_000).long;
        assert_eq!(long.causes[Cause::Look as usize], 10);
        // (Out of time or bytes for 1.9 s, its upload listed for 58 s.)
        assert_eq!(long.causes[Cause::Upload as usize], 1);
        assert_eq!(long.read, 1);
        let named: Vec<u32> = long.examples.iter().map(|l| l.index).collect();
        assert_eq!(named, [100, 9, 8, 7, 6, 5, 4, 3]);
        let line = long.line();
        assert!(
            line.starts_with(
                "stand-in long waits (DARNER_STREAM_STAGES): 11 over 1 s this period; by cause: \"upload listed, until it ran\" 1, \"not looked at\" 10; \
                 1 read by a draw while waiting; examples (longest first, ms from the write): slot 100 \"upload listed, until it ran\" waited 60000, \
                 made by after upload; pass took it first 100 (1 times), first word 100 \"out of time or bytes\", last word 2000 \"upload listed\" (2 words); \
                 stream mark none; upload listed 2000, list submitted 2010, flip not made 2500 (1 times), made ready 60000; \
                 placed without host copy 4.19 MB 1024x1024 levels 11; 1 draw reads; pressure at write off, at end on | slot 9 \"not looked at\" waited 2000, \
                 made by texture pass; pass took it first - (0 times), first word -, last word - (0 words); stream mark memory not known; upload listed -,"
            ),
            "{line}"
        );
        assert_eq!(line.matches(" slot ").count(), LONG_EXAMPLES, "{line}");
        // Taken once.
        assert_eq!(book.taken(63_000).long, Longs::default());
    }

    #[test]
    fn the_lines_name_every_cause() {
        let book = Book::new();
        book.note(HEAP, 1, 1, Began::Placed, 0, false);
        book.drew[SHOWN_NEUTRAL].fetch_add(6, Relaxed);
        book.drew[SHOWN_NOT_TEXTURE].fetch_add(4, Relaxed);
        let [first, second, long, third] = book.taken(2000).lines(5.0, 3, true);
        assert_eq!(
            long,
            "stand-in long waits (DARNER_STREAM_STAGES): 0 over 1 s this period; by cause: none; 0 read by a draw while waiting; \
             examples (longest first, ms from the write): none"
        );
        assert!(first.starts_with("stand-ins (DARNER_STREAM_STAGES): last 5.0 s; texture slots written with a stand-in 1 ([1, 0, 0, 0]"), "{first}");
        assert!(first.contains("still waiting 1, the oldest 2.0 s"), "{first}");
        assert!(
            first.contains("draws that read a stand-in 10 (2.0 a second; [6, 0, 0, 0, 4] by what it showed: neutral, tiny, zero, null, not a texture to sample; 0 of them of a noted title slot; title slots marked by a shader since: 3); host memory pressure on"),
            "{first}"
        );
        for name in CAUSE_NAMES {
            assert!(second.contains(name), "{second}");
        }
        assert!(
            third.starts_with("stand-ins still waiting (DARNER_STREAM_STAGES): 1 slots, [0, 1, 0, 0] by age (under 1 s, 1-10 s, 10-60 s, over 60 s), 0 read by a draw this period; of the 0 waiting over 10 s:"),
            "{third}"
        );
        assert!(third.ends_with("0 read by a draw this period, 0 reads; oldest read: none"), "{third}");
    }
}
