//! Who settles: the waits until everything sent to the card has run
//! ([`super::settle_for_fence`], the present's settle and the sweep's), by
//! the caller that asked, and what a decoration bake's flush
//! (`State::flush_for_bake` in `crate::draw`) found before and after each of
//! its settles.
//!
//! Why: on a three-minute route (2026-12-07) there were 364 settles, 3.9 s in
//! all and up to 40 ms each, 4-12 in one frame at times; 84 % of the wait
//! carried the label of a blocking fence wait, which every caller of
//! `settle_for_fence` shares, and the bursts lined up second by second with
//! the bake's log lines. The suspicion: a bake's flush settles for slot flips
//! that sit in lists not yet submitted, which no settle can land, and so
//! settles again, up to four times a bake. The counters here say which
//! caller waits and, per pass of the flush, why a need was still there after
//! a settle.
//!
//! Cheap and always on: a few relaxed atomics a settle; one line every five
//! seconds, only when something was counted.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;

/// Who asked for a settle.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Settler {
    /// A decoration bake's flush, for slot flips not landed.
    BakeFlush,
    /// A decoration bake, before it reads the title's constants
    /// (`DARNER_BAKE_SETTLE`).
    BakeSettle,
    /// A decoration bake, for the slots it publishes with nothing recorded.
    BakeOther,
    /// A draw out of dynamic view slots.
    OutOfSlots,
    /// A fence wait of the title's that blocks.
    TitleWait,
    /// A library letting go of resources (`crate::external`).
    External,
    /// The sweep of idle host objects, which wants nothing in the air.
    Sweep,
    /// Anything else (a present, a suspend, the upscalers).
    Other,
}

const SETTLERS: usize = 8;

const NAMES: [&str; SETTLERS] = [
    "bake flush",
    "bake settle",
    "bake other",
    "out of dynamic slots",
    "the title's blocking wait",
    "external",
    "the sweep",
    "other",
];

/// By [`Settler`]: settles, microseconds in all, the longest.
static BY: [[AtomicU64; 3]; SETTLERS] = [const { [const { AtomicU64::new(0) }; 3] }; SETTLERS];

/// Of the bake's flush: flushes; flushes by passes made (1, 2, 3, 4); passes
/// that still found a need after their settle, by why (flips in lists not
/// yet submitted, flips in flight, other: levels made again after a
/// submission not yet run); with [`bake_flush_narrow`], settles left out
/// and settles narrowed to a submission.
static BAKE: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];
const FLUSHES: usize = 0;
const PASSES: usize = 1;
const STILL: usize = 5;
const LEFT_OUT: usize = 8;

/// Milliseconds since the first count, at the last line.
static SAID_AT: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// Runs `settle` for `by`, counted and timed.
pub(crate) fn counted<T>(by: Settler, settle: impl FnOnce() -> T) -> T {
    let began = Instant::now();
    let out = settle();
    let us = began.elapsed().as_micros() as u64;
    let row = &BY[by as usize];
    row[0].fetch_add(1, Relaxed);
    row[1].fetch_add(us, Relaxed);
    row[2].fetch_max(us, Relaxed);
    maybe_say();
    out
}

/// What a bake's flush finds for a heap: slot flips in lists not yet
/// submitted; the highest submission among the heap's flips not yet run;
/// the highest among the levels made again after a submission not yet run
/// (of any heap: the flush remakes them in this one).
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) struct BakeNeed {
    pub(crate) unsubmitted: bool,
    pub(crate) in_flight: Option<u64>,
    pub(crate) other: Option<u64>,
}

impl BakeNeed {
    /// From the flips' states: `flips` and `reshown` are the submissions
    /// they wait for, `finished` the last that has run.
    pub(crate) fn of(
        unsubmitted: bool,
        flips: impl IntoIterator<Item = u64>,
        reshown: impl IntoIterator<Item = u64>,
        finished: u64,
    ) -> Self {
        let highest = |all: &mut dyn Iterator<Item = u64>| all.filter(|&after| after > finished).max();
        BakeNeed {
            unsubmitted,
            in_flight: highest(&mut flips.into_iter()),
            other: highest(&mut reshown.into_iter()),
        }
    }

    /// Whether the flush settles for it (as it always has).
    pub(crate) fn any(&self) -> bool {
        self.unsubmitted || self.in_flight.is_some() || self.other.is_some()
    }

    /// What the flush waits for. Without `narrow`, as it always has:
    /// everything in the air while any need is there. With it
    /// ([`bake_flush_narrow`]): flips in lists not yet submitted ask for
    /// nothing, as no settle can land them (the flush promotes them itself
    /// after its loop, as it did after four settles in vain); flips in
    /// flight and levels made again only until the highest submission they
    /// wait for has run, which is when `texture_slots_flip` and
    /// `texture_views_remade` take them.
    pub(crate) fn wait(&self, narrow: bool) -> BakeWait {
        if !narrow {
            return if self.any() { BakeWait::All } else { BakeWait::Nothing };
        }
        match self.in_flight.max(self.other) {
            Some(number) => BakeWait::Until(number),
            None => BakeWait::Nothing,
        }
    }
}

/// What a bake's flush waits for ([`BakeNeed::wait`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum BakeWait {
    Nothing,
    /// Everything in the air ([`super::settle_for_fence`]).
    All,
    /// Until this submission has run ([`super::settle_until`]).
    Until(u64),
}

/// `DARNER_BAKE_FLUSH_NARROW` (on; `=0` off; `DARNER_AB` can flip it):
/// a bake's flush waits as [`BakeNeed::wait`] says with `narrow`.
pub(crate) fn bake_flush_narrow() -> bool {
    crate::toggled!("DARNER_BAKE_FLUSH_NARROW")
}

/// With [`bake_flush_narrow`]: a settle the flush made before and left out.
pub(crate) fn bake_left_out() {
    BAKE[LEFT_OUT].fetch_add(1, Relaxed);
}

/// With [`bake_flush_narrow`]: a settle that waited only up to a submission.
pub(crate) fn bake_narrowed() {
    BAKE[LEFT_OUT + 1].fetch_add(1, Relaxed);
}

/// What one flight in the air writes of title memory once it has run, for
/// [`reads_wait`]: its number, the ranges (from, to) of its declared writes
/// (copies back, texture read-backs, copies of ours, bottom-of-pipe writes),
/// and whether its shaders also wrote title memory that no range declares
/// (in place, or a copy the card owns).
pub(crate) struct FlightWrites {
    pub(crate) number: u64,
    pub(crate) ranges: Vec<(usize, usize)>,
    pub(crate) undeclared: bool,
}

/// Why a settle for reads ([`reads_wait`]) waits for everything.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum KeptFull {
    /// What is read is not known there (the bake's pass over the heap, a
    /// source whose memory is not known).
    Unknown,
    /// A flight in the air writes title memory it does not declare.
    Undeclared,
    /// Flights being landed may write what is read, and none is left behind
    /// them in the line to wait for.
    Landing,
    /// Without the relay nothing waits for less than everything.
    NoRelay,
}

const KEPT_FULL: usize = 4;

/// What a settle for reads of title memory waits for ([`reads_wait`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ReadWait {
    /// Nothing in the air writes what is read.
    Nothing,
    /// Everything in the air, and why.
    All(KeptFull),
    /// Until this submission has run.
    Until(u64),
}

/// What a read of `reads` (from, to) waits for, with `flights` in the air
/// (in the order of the line) and `landing` whether flights being landed
/// may write one of them: the highest flight whose declared writes touch
/// one; everything if any flight writes undeclared memory. Flights being
/// landed come before every flight in the line, so the first of those minus
/// one waits for them (or longer, where numbers were skipped).
pub(crate) fn reads_wait(reads: &[(usize, usize)], flights: &[FlightWrites], landing: bool) -> ReadWait {
    if flights.iter().any(|f| f.undeclared) {
        return ReadWait::All(KeptFull::Undeclared);
    }
    let meets = |&(from, to): &(usize, usize)| reads.iter().any(|&(at, end)| at < end && from < to && at < to && from < end);
    let mut need = flights.iter().filter(|f| f.ranges.iter().any(meets)).map(|f| f.number).max();
    if landing {
        match flights.iter().map(|f| f.number).min() {
            Some(first) => need = need.max(Some(first.saturating_sub(1))),
            None => return ReadWait::All(KeptFull::Landing),
        }
    }
    match need {
        Some(number) => ReadWait::Until(number),
        None => ReadWait::Nothing,
    }
}

/// `DARNER_BAKE_SETTLE_NARROW=1` (off; `DARNER_AB` can flip it): a
/// decoration bake's settle before it reads title memory waits only for the
/// flights whose declared writes touch what it reads ([`reads_wait`]).
pub(crate) fn bake_settle_narrow() -> bool {
    crate::asked_for!("DARNER_BAKE_SETTLE_NARROW")
}

/// With [`bake_settle_narrow`]: bake settles narrowed to a submission, left
/// out (nothing in the air wrote what the bake reads), kept whole by
/// [`KeptFull`].
static BAKE_SETTLE: [AtomicU64; 2 + KEPT_FULL] = [const { AtomicU64::new(0) }; 2 + KEPT_FULL];

/// With [`bake_settle_narrow`]: what one settle of a bake (of its phases)
/// waited for.
pub(crate) fn bake_settle_was(wait: ReadWait) {
    let at = match wait {
        ReadWait::Until(_) => 0,
        ReadWait::Nothing => 1,
        ReadWait::All(why) => 2 + why as usize,
    };
    BAKE_SETTLE[at].fetch_add(1, Relaxed);
}

/// A bake's flush is done after `passes` passes of its loop (1 to 4).
pub(crate) fn bake_flushed(passes: usize) {
    BAKE[FLUSHES].fetch_add(1, Relaxed);
    BAKE[PASSES + passes.clamp(1, 4) - 1].fetch_add(1, Relaxed);
    maybe_say();
}

/// A pass of a bake's flush settled and found `need` after it.
pub(crate) fn still_needed(need: &BakeNeed) {
    if need.unsubmitted {
        BAKE[STILL].fetch_add(1, Relaxed);
    }
    if need.in_flight.is_some() {
        BAKE[STILL + 1].fetch_add(1, Relaxed);
    }
    if need.other.is_some() {
        BAKE[STILL + 2].fetch_add(1, Relaxed);
    }
}

/// The line, every five seconds, when anything was counted since the last.
fn maybe_say() {
    let now = now_ms();
    let said = SAID_AT.load(Relaxed);
    if now < said + 5000 || SAID_AT.compare_exchange(said, now, Relaxed, Relaxed).is_err() {
        return;
    }
    let by: Vec<[u64; 3]> = BY.iter().map(|row| row.each_ref().map(|c| c.swap(0, Relaxed))).collect();
    let bake: [u64; 10] = BAKE.each_ref().map(|c| c.swap(0, Relaxed));
    let settle: [u64; 2 + KEPT_FULL] = BAKE_SETTLE.each_ref().map(|c| c.swap(0, Relaxed));
    if by.iter().all(|row| row[0] == 0) && bake[FLUSHES] == 0 && settle.iter().all(|&n| n == 0) {
        return;
    }
    let callers: Vec<String> = NAMES
        .iter()
        .zip(&by)
        .filter(|(_, row)| row[0] > 0)
        .map(|(name, row)| {
            format!("{name} {} ({:.1} ms, longest {:.1})", row[0], row[1] as f64 / 1000.0, row[2] as f64 / 1000.0)
        })
        .collect();
    tracing::info!(
        "settles by caller, in the last 5 seconds: {}; bake flushes {}, by passes 1/2/3/4: {}/{}/{}/{}, passes that still found a need after their settle: {} for flips in lists not yet submitted, {} for flips in flight, {} other; narrowed (DARNER_BAKE_FLUSH_NARROW): {} settles left out, {} settles narrowed; bake settles (DARNER_BAKE_SETTLE_NARROW): {} narrowed, {} left out, kept full {} (sources not known {}, undeclared writes in the air {}, being landed {}, no relay {})",
        if callers.is_empty() { "none".to_string() } else { callers.join(", ") },
        bake[FLUSHES],
        bake[PASSES],
        bake[PASSES + 1],
        bake[PASSES + 2],
        bake[PASSES + 3],
        bake[STILL],
        bake[STILL + 1],
        bake[STILL + 2],
        bake[LEFT_OUT],
        bake[LEFT_OUT + 1],
        settle[0],
        settle[1],
        settle[2..].iter().sum::<u64>(),
        settle[2],
        settle[3],
        settle[4],
        settle[5],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bake_waits_only_for_flips_a_settle_can_land() {
        // Flips by state, with submission 10 run: unsubmitted, in flight
        // (12, 15), landed (7), and levels made again after 11.
        let need = BakeNeed::of(true, [12, 7, 15], [11], 10);
        assert_eq!(need, BakeNeed { unsubmitted: true, in_flight: Some(15), other: Some(11) });
        assert_eq!(need.wait(false), BakeWait::All);
        assert_eq!(need.wait(true), BakeWait::Until(15));
        // Only in lists not yet submitted: before, a settle; now none.
        let pending = BakeNeed::of(true, [3], [], 10);
        assert_eq!(pending.wait(false), BakeWait::All);
        assert_eq!(pending.wait(true), BakeWait::Nothing);
        // Levels alone wait for theirs.
        assert_eq!(BakeNeed::of(false, [], [14], 10).wait(true), BakeWait::Until(14));
        // All landed: no settle either way.
        let landed = BakeNeed::of(false, [9, 10], [4], 10);
        assert_eq!((landed.wait(false), landed.wait(true)), (BakeWait::Nothing, BakeWait::Nothing));
    }

    #[test]
    fn a_read_waits_for_the_highest_flight_that_writes_it() {
        let flight = |number, ranges: &[(usize, usize)]| FlightWrites { number, ranges: ranges.to_vec(), undeclared: false };
        let air = [flight(7, &[(0x100, 0x200)]), flight(8, &[(0x1000, 0x1100)]), flight(9, &[(0x180, 0x190), (0x5000, 0x6000)])];
        // Touched by 7 and 9: until 9.
        assert_eq!(reads_wait(&[(0x150, 0x160), (0x188, 0x189)], &air, false), ReadWait::Until(9));
        // Touched by 8 alone (a read ending where a write begins does not touch).
        assert_eq!(reads_wait(&[(0x0f00, 0x1000), (0x10ff, 0x1200)], &air, false), ReadWait::Until(8));
        // Touched by none: no wait; nothing read, or nothing in the air, neither.
        assert_eq!(reads_wait(&[(0x200, 0x1000), (0x6000, 0x7000)], &air, false), ReadWait::Nothing);
        assert_eq!(reads_wait(&[], &air, false), ReadWait::Nothing);
        assert_eq!(reads_wait(&[(0x100, 0x200)], &[], false), ReadWait::Nothing);
        // An empty read touches nothing.
        assert_eq!(reads_wait(&[(0x150, 0x150)], &air, false), ReadWait::Nothing);
        // A flight that writes undeclared memory: everything, touched or not.
        let undeclared = [flight(7, &[(0x100, 0x200)]), FlightWrites { undeclared: true, ..flight(8, &[]) }];
        assert_eq!(reads_wait(&[(0x6000, 0x7000)], &undeclared, false), ReadWait::All(KeptFull::Undeclared));
        // Flights being landed write it: at least until those before the
        // first in the line, or everything with none in the line.
        assert_eq!(reads_wait(&[(0x6000, 0x7000)], &air, true), ReadWait::Until(6));
        assert_eq!(reads_wait(&[(0x150, 0x160)], &air, true), ReadWait::Until(7));
        assert_eq!(reads_wait(&[(0x150, 0x160)], &[], true), ReadWait::All(KeptFull::Landing));
    }
}
