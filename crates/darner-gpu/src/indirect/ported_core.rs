//! `DARNER_PORTED_CORE_INDIRECT=1` (off by default): indirect draws, mesh
//! dispatches and dispatches read their records where the title wrote them
//! ([`super::direct`], as its mode 1), together with what makes that safe
//! in the port source.
//!
//! The port source executes a record as the title made it and bounds
//! nothing (its `draw.rs` `execute_indirect`): by the title's ordering a
//! record holds what its writer put there when it is executed. That only
//! holds while the writer ran. A record no writer filled keeps what the
//! title left in the slot, all ones, and a draw of four billion vertices or
//! a dispatch past the host's limits runs until the display driver is
//! reset: the hang `DARNER_INDIRECT_DIRECT` alone gave at world entry. The
//! port source never loses a writer: a draw or dispatch whose pipeline is
//! being made waits for it, however long (its `pipeline/make.rs` `ready`,
//! `waits_for_all`). Darner dropped them: past a frame's wait budget, past
//! a held frame's limit, for a program left out on purpose
//! (`DARNER_LEAVE_OUT`), or when a binding failed.
//!
//! So with the switch:
//! - a draw or dispatch waits for its pipeline until it is made
//!   ([`on`], asked by `crate::pipeline::make::ready`): no budget, no held
//!   frame's limit. (A compile the memory guard put off, a program that
//!   does not translate and one left out still give none.)
//! - every draw or dispatch that did not run for want of its pipeline or
//!   its binding is noted ([`writer_dropped`]), and from that frame to
//!   [`HOLD`] frames after it no record is executed directly ([`mode`]
//!   gives 0): they go through the clamp as without the switch, which
//!   empties a record of all ones and charges the list's budget.
//!
//! `DARNER_INDIRECT_DIRECT`'s own behaviour is unchanged: alone it has
//! neither; with both set, its mode is kept and these two hold.
//!
//! shortcut: what was dropped is not matched to the records it writes: any
//! dropped pass holds every record back. A program dropped in every frame
//! (one named in `DARNER_LEAVE_OUT`, one that does not translate) so keeps
//! the direct path off for the whole run; the log names it.
//! shortcut: a list recorded on another thread, before the drop was noted
//! in the same frame, has its records direct already.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Whether the switch is on.
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = parse(std::env::var("DARNER_PORTED_CORE_INDIRECT").ok().as_deref());
        if on {
            tracing::info!(
                hold_frames = HOLD,
                "indirect executions read their records where the title wrote them, draws and dispatches wait for \
                 their pipelines until made, and a frame with a dropped pass goes through the clamp \
                 (DARNER_PORTED_CORE_INDIRECT=1)"
            );
        }
        on
    })
}

/// [`on`] from the switch's value.
fn parse(value: Option<&str>) -> bool {
    value.map(str::trim) == Some("1")
}

/// The frames after a dropped pass's in which records still go through the
/// clamp: a record written in one frame and executed in the next is the
/// longest the title keeps one (its `_Prev` passes).
const HOLD: u64 = 2;

/// The frame a pass was last dropped in (`u64::MAX`: none yet).
static LAST_DROP: AtomicU64 = AtomicU64::new(u64::MAX);
/// Passes dropped since the start, and executions sent through the clamp
/// for them.
static DROPS: AtomicU64 = AtomicU64::new(0);
static HELD_BACK: AtomicU64 = AtomicU64::new(0);
/// Whether the last execution asked was held back (for the lines that say
/// when that changes).
static HOLDING: AtomicBool = AtomicBool::new(false);

/// A draw or dispatch did not run on the host (no pipeline, or it could not
/// be bound): what it writes was not written, an indirect record perhaps.
/// `what` names it for the log. Nothing without the switch.
pub(crate) fn writer_dropped(what: impl FnOnce() -> String) {
    if !on() {
        return;
    }
    LAST_DROP.store(crate::frame::current(), Ordering::Relaxed);
    let n = DROPS.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= 8 || n.is_power_of_two() {
        tracing::info!(
            n,
            frame = crate::frame::current(),
            what = %what(),
            "a pass did not run: indirect records go through the clamp for this frame and the next {HOLD} \
             (DARNER_PORTED_CORE_INDIRECT)"
        );
    }
}

/// Whether records are held back in frame `now` for a pass last dropped in
/// frame `last`.
fn held(last: u64, now: u64) -> bool {
    last != u64::MAX && now <= last.saturating_add(HOLD)
}

/// The mode of [`super::direct`] for an execution recorded now: its own
/// switch's without this one; with it, 0 (clamped) while a dropped pass
/// holds the records back, else the other switch's mode if it is set, else
/// 1 (as the port source).
pub(crate) fn mode() -> u8 {
    let own = super::direct::mode();
    if !on() {
        return own;
    }
    let holds = held(LAST_DROP.load(Ordering::Relaxed), crate::frame::current());
    if holds {
        HELD_BACK.fetch_add(1, Ordering::Relaxed);
    }
    if HOLDING.swap(holds, Ordering::Relaxed) != holds {
        static TOLD: AtomicU64 = AtomicU64::new(0);
        let n = TOLD.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 16 || n.is_power_of_two() {
            tracing::info!(
                direct = !holds,
                frame = crate::frame::current(),
                dropped_passes = DROPS.load(Ordering::Relaxed),
                executions_clamped_for_them = HELD_BACK.load(Ordering::Relaxed),
                "indirect records: direct or through the clamp changed (DARNER_PORTED_CORE_INDIRECT)"
            );
        }
    }
    mode_for(own, holds)
}

/// [`mode`] with the switch on.
fn mode_for(own: u8, holds: bool) -> u8 {
    match (holds, own) {
        (true, _) => 0,
        (false, 0) => 1,
        (false, own) => own,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_is_on_with_one_only() {
        assert!(parse(Some("1")));
        assert!(parse(Some(" 1 ")));
        assert!(!parse(None));
        assert!(!parse(Some("0")));
        assert!(!parse(Some("2")));
        assert!(!parse(Some("yes")));
    }

    #[test]
    fn a_dropped_pass_holds_its_frame_and_the_next() {
        assert!(!held(u64::MAX, 0));
        assert!(!held(u64::MAX, u64::MAX));
        assert!(held(10, 10));
        assert!(held(10, 10 + HOLD));
        assert!(!held(10, 11 + HOLD));
        // A drop noted by a thread already in the next frame.
        assert!(held(10, 9));
        assert!(held(u64::MAX - 1, u64::MAX - 1));
    }

    #[test]
    fn held_back_is_clamped_and_free_is_direct() {
        for own in 0..=3 {
            assert_eq!(mode_for(own, true), 0);
        }
        assert_eq!(mode_for(0, false), 1);
        assert_eq!(mode_for(2, false), 2);
        assert_eq!(mode_for(3, false), 3);
    }

    #[test]
    fn held_back_nothing_runs_direct() {
        // Whatever the kind, mode 0 clamps (`super::direct::runs_direct`).
        for kind in [0, 1, 2, 10] {
            assert!(!crate::indirect::direct::runs_direct(mode_for(1, true), kind, Some("3b471c122be79b3e"), 0, None));
        }
        assert!(crate::indirect::direct::runs_direct(mode_for(0, false), 10, None, 0, None));
    }
}
