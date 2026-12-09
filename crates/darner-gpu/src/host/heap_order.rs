//! The heap buffer pass's refreshes put in the order lists are submitted,
//! not the order they were translated (`DARNER_THIN_HEAP_ORDER`, on unless `0`, with thin
//! lists, `crate::list::thin`).
//!
//! The pass over the heap's buffer views (`crate::draw::State::heap_buffers`)
//! runs once a frame, in the first list translated that frame with a shader
//! that picks buffers by index. It records refreshes of the host copies the
//! heap's buffer views show as steps of that list; their bytes are taken from
//! title memory when that list is submitted (`HostList::run_deferred`, the
//! submission's batch). Lists translated after it in the same frame skip the
//! pass and record none of their own. With thin lists such a list can be
//! submitted before the pass's list: it runs on host copies the pass has not
//! brought up to date (last frame's bytes, or none for a copy first made by
//! the pass), e.g. a material palette read by index, all characters black.
//!
//! So the refreshes a pass finds are also queued here, and each submission
//! first claims what is queued, as steps in front of its first list's
//! ([`take_into`]). The same guard as the texture pass's uploads
//! (`crate::texture::hoist`): a pass opens it before it marks the frame's
//! pass done and holds it until its refreshes are queued (on the thread that
//! does the pass aside, `crate::host::aside`); a list can only skip the pass
//! after that mark, and is translated whole before it is submitted, so its
//! submission waits for the pass (at most `DARNER_THIN_UPLOAD_WAIT_US`) and
//! claims its refreshes ahead of it. The pass's own list keeps its steps:
//! claimed by an earlier submission, they run twice (only pages written
//! since are copied again where memory is write-watched).
//!
//! `DARNER_PORTED_CORE_SUBMIT=1` ([`marks`]): such a submission waits only
//! for the passes opened by the time its lists skipped ([`mark`], noted at
//! the skip), not for every pass open when it takes. The pass a list skipped
//! was marked begun, and so opened, before the list saw the mark; a pass
//! opened after that is a later frame's, begun by a list translated ahead
//! (thin lists run ahead of the submitting thread), and its own list keeps
//! its refreshes, while a list that skips it notes it and waits for it at its
//! own submission. With the port's memory switches on, the submissions
//! waited 1.1-1.5 s in 5 s for such passes (up to 54 ms at once), on the
//! submitting thread and under the submission lock.

use super::*;
use crate::texture::hoist::{Hoist, Open};
use std::sync::atomic::AtomicU64;

/// The refreshes one pass found.
pub(crate) struct Pass {
    refreshes: Vec<aside::Refresh>,
}

static QUEUED: Hoist<Pass> = Hoist::new();

/// Whether `DARNER_THIN_HEAP_ORDER` is on (unless `0`; thin lists or not).
fn wanted() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("DARNER_THIN_HEAP_ORDER").is_none_or(|v| v != "0"))
}

/// Whether the heap buffer pass's refreshes are claimed by the next
/// submission: asked, and lists are thin.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = wanted() && crate::list::thin::on();
        if on {
            tracing::info!(
                limit_us = crate::texture::hoist::wait_limit().as_micros() as u64,
                "thin lists: the heap buffer pass's refreshes are claimed by the next submission, ahead of its lists \
                 (DARNER_THIN_HEAP_ORDER)"
            );
        }
        on
    })
}

/// `DARNER_PORTED_CORE_SUBMIT=1`, read once: a submission waits only for the
/// passes its lists' skips name (see the module's text; off: for every pass
/// open when it takes, as before).
pub(crate) fn marks() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("DARNER_PORTED_CORE_SUBMIT").is_some_and(|v| v == "1");
        if on {
            tracing::info!(
                "DARNER_PORTED_CORE_SUBMIT=1: a submission whose lists skipped the heap buffer pass waits only for the passes \
                 opened by the time they skipped it, not for later frames' passes"
            );
        }
        on
    })
}

/// The passes opened so far: noted by a list as it skips the frame's pass
/// (after it saw the pass marked begun), for [`take_into`].
pub(crate) fn mark() -> u64 {
    QUEUED.opened()
}

/// How a submission takes what passes queued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum How {
    /// What is queued now; open passes stay for a later take.
    Queued,
    /// After the passes numbered up to this one have ended.
    Before(u64),
    /// After every pass open now has ended (closing the epoch).
    Open,
}

/// For a submission: whether one of its lists `skipped` the frame's pass,
/// the most passes opened at its skips (`mark`, 0: none noted), and whether
/// [`marks`] are on.
fn how(skipped: bool, mark: u64, marks: bool) -> How {
    match (skipped, marks && mark > 0) {
        (false, _) => How::Queued,
        (true, true) => How::Before(mark),
        (true, false) => How::Open,
    }
}

/// Taken before the pass marks the frame's pass done; held until its
/// refreshes are queued ([`push`]), on whatever thread does the pass.
pub(crate) fn open() -> Open<'static, Pass> {
    QUEUED.open_detached()
}

/// Counts since the last five-second line: passes queued, their ranges,
/// passes claimed, ranges claimed, bytes of them, takes that waited, wait
/// µs, longest wait µs, timeouts; with [`marks`]: takes after a mark, and
/// of them those with passes opened after the mark (left to later takes).
static STATS: [AtomicU64; 11] = [const { AtomicU64::new(0) }; 11];

/// What a pass found, queued for the next submission; `open` ends after.
pub(crate) fn push(open: Open<'static, Pass>, refreshes: &[aside::Refresh]) {
    if !refreshes.is_empty() {
        STATS[0].fetch_add(1, Ordering::Relaxed);
        STATS[1].fetch_add(refreshes.len() as u64, Ordering::Relaxed);
        QUEUED.push(Pass { refreshes: refreshes.to_vec() });
    }
    drop(open);
}

/// The steps of what `passes` found, in the order found, and their bytes.
fn steps(passes: &[Pass]) -> (Vec<Step>, u64) {
    let mut bytes = 0;
    let steps = passes
        .iter()
        .flat_map(|p| &p.refreshes)
        .filter(|(_, from, to)| to > from)
        .map(|(shadow, from, to)| {
            bytes += to - from;
            // (Not named for `crate::winused`: the pass named its views' ranges.)
            Step::Refresh(shadow.clone(), *from as usize, (to - from) as usize)
        })
        .collect();
    (steps, bytes)
}

/// Whether a submission waits only for passes that its lists may have
/// skipped (`DARNER_HEAP_WAIT_NEEDED=1`; off by default: it waits for every
/// pass not ended, also one begun for lists translated ahead of it).
fn wait_needed() -> bool {
    crate::toggled!("DARNER_HEAP_WAIT_NEEDED")
}

/// At a submission, under its lock, before anything looks at its steps:
/// what passes queued goes in front of `first`'s steps. Only when one of its
/// lists `skipped` the frame's pass does it wait for the passes still open
/// (with `DARNER_HEAP_WAIT_NEEDED=1`: when `needed`, as `waits_for` says);
/// else it takes what is queued, and the open passes stay for the next
/// take. Every submission waited: pmfwiw's RTX 4070 Ti, .03 against the
/// release, 63 ms a second, 3.2 ms a frame under the submission lock, the
/// title 4.8 ms a frame longer at presents, five times as many frames over
/// 50 ms ("feels heavy" at the same frame rate). `mark`: the most passes
/// opened at its lists' skips ([`mark`]; 0: none noted), with [`marks`] the
/// only ones waited for.
pub(crate) fn take_into(first: &HostList, needed: bool, skipped: bool, mark: u64) {
    let wait = if wait_needed() { needed } else { skipped };
    let taken = match how(wait, mark, marks()) {
        How::Queued => QUEUED.take_queued(),
        How::Open => QUEUED.take(crate::texture::hoist::wait_limit()),
        How::Before(mark) => {
            STATS[9].fetch_add(1, Ordering::Relaxed);
            if QUEUED.opened() > mark {
                STATS[10].fetch_add(1, Ordering::Relaxed);
            }
            QUEUED.take_before(mark, crate::texture::hoist::wait_limit())
        }
    };
    let us = taken.waited.as_micros() as u64;
    if us > 0 {
        STATS[5].fetch_add(1, Ordering::Relaxed);
        STATS[6].fetch_add(us, Ordering::Relaxed);
        STATS[7].fetch_max(us, Ordering::Relaxed);
    }
    STATS[8].fetch_add(u64::from(taken.timed_out), Ordering::Relaxed);
    if taken.items.is_empty() {
        return;
    }
    let (steps, bytes) = steps(&taken.items);
    STATS[2].fetch_add(taken.items.len() as u64, Ordering::Relaxed);
    STATS[3].fetch_add(steps.len() as u64, Ordering::Relaxed);
    STATS[4].fetch_add(bytes, Ordering::Relaxed);
    first.deferred().copies.splice(0..0, steps);
}

/// Which passes a submission's lists may have skipped (`DARNER_SUBMIT_DETAIL`
/// to count it, `DARNER_HEAP_WAIT_NEEDED` to act on it): the passes begun so
/// far, numbered, and those of them not ended. A pass takes its number and
/// is put among those not ended before its frame is marked as having one; a
/// list that finds the mark (and skips it) reads a number not below it, and
/// remembers that. So a submission whose lists' latest is below every pass
/// not ended cannot have skipped any of those, and what those that ended
/// queued is there (they are taken from the set after it is queued). A list
/// that asks for no pass picks no buffer from the heap, so it skips none.
static BEGUN: AtomicU64 = AtomicU64::new(0);
static NOT_ENDED: Mutex<std::collections::BTreeSet<u64>> = Mutex::new(std::collections::BTreeSet::new());

/// Whether passes are numbered.
fn numbered() -> bool {
    submit_detail::on() || wait_needed()
}

/// A pass counted as not ended until this is dropped.
pub(crate) struct Counted(Option<u64>);

impl Counted {
    pub(crate) fn number(&self) -> Option<u64> {
        self.0
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        if let Some(n) = self.0 {
            NOT_ENDED.lock().unwrap_or_else(|e| e.into_inner()).remove(&n);
        }
    }
}

/// The number of a pass about to be marked, if its frame has none yet (a
/// list that then finds the mark drops it).
pub(crate) fn reserve() -> Counted {
    if !numbered() {
        return Counted(None);
    }
    let mut not_ended = NOT_ENDED.lock().unwrap_or_else(|e| e.into_inner());
    let n = BEGUN.fetch_add(1, Ordering::SeqCst) + 1;
    not_ended.insert(n);
    Counted(Some(n))
}

/// `list` depends on passes up to `pass`, or up to the latest begun.
pub(crate) fn stamp(list: &HostList, pass: Option<u64>) {
    if numbered() {
        list.heap_pass.fetch_max(pass.unwrap_or_else(|| BEGUN.load(Ordering::SeqCst)), Ordering::Relaxed);
    }
}

/// Whether passes were not ended when a submission came to wait, and whether
/// its lists may have skipped one of them.
#[derive(Default)]
pub(super) struct Waits(Option<(bool, bool)>);

pub(super) fn waits_for(runs: &[&HostList]) -> Waits {
    if !numbered() {
        return Waits(None);
    }
    let latest = runs.iter().map(|l| l.heap_pass.load(Ordering::Relaxed)).max().unwrap_or(0);
    let first = NOT_ENDED.lock().unwrap_or_else(|e| e.into_inner()).first().copied();
    Waits(Some((first.is_some(), first.is_some_and(|n| n <= latest))))
}

impl Waits {
    /// Whether the submission has to wait (unknown: it has).
    pub(super) fn needed(&self) -> bool {
        self.0.is_none_or(|(_, needed)| needed)
    }

    pub(super) fn ended(self, ns: u64) {
        if let Waits(Some((open, needed))) = self
            && submit_detail::on()
        {
            submit_detail::heap_waited(open, needed, ns);
        }
    }
}

/// The five-second line (when on).
pub(crate) fn line() {
    if !on() {
        return;
    }
    let [passes, ranges, claimed, moved, bytes, waits, wait_us, longest, timeouts, marked, later] =
        STATS.each_ref().map(|s| s.swap(0, Ordering::Relaxed));
    tracing::info!(
        "thin heap order: {passes} heap buffer passes queued ({ranges} ranges), {claimed} claimed ahead by a submission: \
         {moved} ranges, {:.1} MB; waited for passes {waits} times, {wait_us} us in all, longest {longest} us, {timeouts} \
         timeouts; {marked} takes waited only for the passes their lists skipped (DARNER_PORTED_CORE_SUBMIT), {later} of them \
         with later passes opened, not waited for",
        bytes as f64 / 1e6
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::texture::hoist::Hoist;
    use std::time::Duration;

    #[test]
    fn a_submission_waits_by_its_mark_only_with_the_switch() {
        assert_eq!(how(false, 0, false), How::Queued);
        assert_eq!(how(false, 7, true), How::Queued);
        assert_eq!(how(true, 7, false), How::Open);
        assert_eq!(how(true, 0, true), How::Open);
        assert_eq!(how(true, 7, true), How::Before(7));
    }

    /// The pass a list skipped has ended: its take does not wait for a pass
    /// opened after the skip (a later frame's), which stays open, and gets
    /// what the skipped pass queued.
    #[test]
    fn a_take_by_mark_leaves_later_passes_open() {
        let hoist = Hoist::<u32>::new();
        let frame_pass = hoist.open_detached();
        // The list skips: the frame's pass is among those opened.
        let mark = hoist.opened();
        hoist.push(1);
        drop(frame_pass);
        let next_frame_pass = hoist.open_detached();
        let taken = hoist.take_before(mark, Duration::from_secs(10));
        assert!(!taken.timed_out);
        assert!(taken.waited < Duration::from_secs(1));
        assert_eq!(taken.items, vec![1]);
        hoist.push(2);
        drop(next_frame_pass);
        assert_eq!(hoist.take_queued().items, vec![2]);
    }

    /// The skipped pass still open: the take waits for it.
    #[test]
    fn a_take_by_mark_waits_for_the_skipped_pass() {
        let hoist = std::sync::Arc::new(Hoist::<u32>::new());
        let (opened, wait_opened) = std::sync::mpsc::channel();
        let pass = {
            let hoist = hoist.clone();
            std::thread::spawn(move || {
                let open = hoist.open_detached();
                opened.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(30));
                hoist.push(3);
                drop(open);
            })
        };
        wait_opened.recv().unwrap();
        let mark = hoist.opened();
        let taken = hoist.take_before(mark, Duration::from_secs(10));
        assert!(!taken.timed_out);
        assert_eq!(taken.items, vec![3]);
        pass.join().unwrap();
    }
}

