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
            Step::Refresh(shadow.clone(), *from as usize, (to - from) as usize)
        })
        .collect();
    (steps, bytes)
}

/// At a submission, under its lock, before anything looks at its steps:
/// what passes queued goes in front of `first`'s steps. Only when one of its
/// lists `skipped` the frame's pass does it wait for the passes still open;
/// else it takes what is queued, and the open passes stay for the next
/// take. Every submission waited: pmfwiw's RTX 4070 Ti, .03 against the
/// release, 63 ms a second, 3.2 ms a frame under the submission lock, the
/// title 4.8 ms a frame longer at presents, five times as many frames over
/// 50 ms ("feels heavy" at the same frame rate). `mark`: the most passes
/// opened at its lists' skips ([`mark`]; 0: none noted), with [`marks`] the
/// only ones waited for.
pub(crate) fn take_into(first: &HostList, skipped: bool, mark: u64) {
    let taken = match how(skipped, mark, marks()) {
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

