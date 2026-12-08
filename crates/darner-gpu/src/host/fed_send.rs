//! The fed graphics heap's copies ahead of a host submission's lists
//! (`DARNER_PORTED_CORE_CONST=1`, `crate::ported_core_const`; nothing here
//! is reached with it off).
//!
//! The port source's `heapfeed::send`: every copy taken for the submission
//! (and for earlier ones not sent yet) goes to a copy queue in the order
//! taken, and the submission's lists run behind them. This is the one place
//! that hands them to a queue. It uses the transport of [`super::heapfeed`]
//! for now: the copy queue waits for everything on the drawing queue so
//! far, and the drawing queue then waits for the copies. The port source's
//! own relay (`Host::copy_send`, then `Host::behind_copies` ahead of each
//! `ExecuteCommandLists`) does not have the copy queue wait for the drawing
//! queue; when it is here, [`send`]'s body is where it goes.
use super::*;

/// Ahead of submission `number`'s lists, on the thread that sends them and
/// right before they go to the drawing queue: the fed heap's copies taken up
/// to that submission (`crate::ported_core_const::pending`) are put on the
/// copy queue, in order, and the drawing queue behind them. A copy over
/// bytes an earlier one writes goes in a later list
/// (`crate::ported_core_const::runs`).
pub(super) fn send(host: &Host, number: u64) {
    let pending = crate::ported_core_const::pending(number);
    if pending.is_empty() {
        return;
    }
    let (mut copies, mut bytes, mut lists) = (0u64, 0u64, 0u64);
    for taken in &pending {
        let spans: Vec<(u64, u64)> = taken.queued.iter().map(|q| (q.at, q.len)).collect();
        for run in crate::ported_core_const::runs(&spans) {
            let part = &taken.queued[run];
            // SAFETY: the card buffer is held by the feed for the run; an
            // upload buffer of its own is retired below, an arena's piece is
            // kept by its arena until submission `number` has finished
            // (`heapfeed::take_for_send`); the ranges were cut for them.
            let prepared = unsafe { heapfeed::prepare(host, part.iter().map(|q| (&taken.to, q.at, &q.buffer, q.offset, q.len))) };
            let Some(prepared) = prepared else {
                if part.iter().all(|q| q.len == 0) {
                    continue;
                }
                // Bytes the title announced would never reach the card.
                fail(format_args!("no list of the copy queue for the fed graphics heap's copies (DARNER_PORTED_CORE_CONST)"));
            };
            prepared.send(&host.queue);
            lists += 1;
            copies += part.len() as u64;
            bytes += part.iter().map(|q| q.len).sum::<u64>();
        }
    }
    // A buffer of its own is kept until the submissions running now have
    // finished (the lists that copy from it are among them).
    for taken in pending {
        for q in taken.queued {
            if q.arena.is_none() {
                retire(q.buffer);
            }
        }
    }
    crate::ported_core_const::sent(copies, bytes, lists);
}
