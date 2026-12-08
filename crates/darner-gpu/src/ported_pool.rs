//! The port's copies of title buffers read where a ReBAR pool holds their
//! bytes (`DARNER_PORTED_USE_POOL`; on unless `0`, and only where a pool
//! exists, `crate::rebar_pool::any`).
//!
//! With the owned path (`DARNER_PORTED_OWNED=1` or
//! `DARNER_PORTED_CORE_UPLOAD=1`), a buffer object of `crate::bufobj`'s
//! class got a card buffer of its own (`Shadow::uploaded_copy`, on 64 KiB,
//! counted by the card ledger as other-local), filled by the CPU reading the
//! title's bytes and sent up on the copy queue at its first use and at each
//! write lock's close. Inside a pool of card memory the CPU maps
//! (`DARNER_REBAR_POOLS`) those bytes are already on the card, where the
//! title writes them: the copy held them twice, and every upload read the
//! pool on the CPU (about 1 us a read: the pools' line counted ~27 MB a
//! frame read from `host::read_title`).
//!
//! On, such a buffer is placed in the pool instead (`crate::port::place_for`,
//! as the rebar side places any title buffer there): no card buffer of its
//! own, nothing read, sent up or compared; the pool's buffer is bound at the
//! buffer's offset. What keeps the copy of its own, and is counted why:
//! - a buffer outside every pool (the coherent heaps, the alias pool);
//! - memory the GPU owns (a taken buffer of the write-combined heap): the
//!   GPU writes it, and the port's handling of what it writes (readback
//!   objects, constants read from the copy) rests on the copy;
//! - a buffer whose 64 KiB pages run across a pool's edge;
//! - one the pool refused to place.
//!
//! Off (`DARNER_PORTED_USE_POOL=0`), or with no pool (`DARNER_GPU_UPLOAD=0`,
//! `DARNER_REBAR_POOLS=0`), every copy is made as before; with no pool
//! nothing is counted or logged either.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

const K64: u64 = 64 << 10;

/// Why a copy of the port did or did not come from a pool.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Outcome {
    /// Placed in the pool: no card buffer of its own.
    Served = 0,
    /// Outside every pool.
    NotInPool = 1,
    /// Memory the GPU owns (shaders write it): today's copy.
    GpuWritten = 2,
    /// Its 64 KiB pages run across a pool's edge.
    Straddles = 3,
    /// The pool refused to place it.
    Refused = 4,
    /// In a pool, with `DARNER_PORTED_USE_POOL=0`.
    Off = 5,
}

const OUTCOMES: usize = 6;

/// What to do with a copy, before any placement is tried.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Decision {
    /// Try to place it in the pool.
    Try,
    /// Make the copy as before, for this reason.
    Own(Outcome),
}

/// `DARNER_PORTED_USE_POOL`, on unless `0`, read once.
fn asked() -> bool {
    crate::toggled!("DARNER_PORTED_USE_POOL")
}

/// The decision for a copy of `[start, start + len)` with the switch `on`,
/// `gpu_written` for memory the GPU owns, given whether a range shares a
/// byte with a pool (`overlaps`) and lies wholly in one (`contains`). The
/// pages are those `crate::port::place_in` places: 64 KiB around the range.
pub(crate) fn decide_with(
    on: bool,
    start: u64,
    len: u64,
    gpu_written: bool,
    overlaps: impl Fn(u64, u64) -> bool,
    contains: impl Fn(u64, u64) -> bool,
) -> Decision {
    if len == 0 || !overlaps(start, len) {
        return Decision::Own(Outcome::NotInPool);
    }
    if !on {
        return Decision::Own(Outcome::Off);
    }
    if gpu_written {
        return Decision::Own(Outcome::GpuWritten);
    }
    let at = start & !(K64 - 1);
    let Some(end) = start.checked_add(len).and_then(|e| e.checked_next_multiple_of(K64)) else {
        return Decision::Own(Outcome::Straddles);
    };
    if !contains(at, end - at) || !contains(start, len) {
        return Decision::Own(Outcome::Straddles);
    }
    Decision::Try
}

/// Since the start: per [`Outcome`], copies and the bytes of their card
/// buffers (on 64 KiB: what a copy of its own takes, or would have).
static STATS: [AtomicU64; 2 * OUTCOMES] = [const { AtomicU64::new(0) }; 2 * OUTCOMES];

/// Counts one copy of `len` title bytes with `outcome`.
pub(crate) fn noted(outcome: Outcome, len: u64) {
    let i = outcome as usize;
    STATS[2 * i].fetch_add(1, Relaxed);
    STATS[2 * i + 1].fetch_add(len.next_multiple_of(K64), Relaxed);
}

/// The port's copy of the title buffer `[start, start + len)` (a buffer
/// object in its class, or memory the GPU owns: `gpu_written`), placed in a
/// pool where one holds it ([`decide_with`]), counted either way. `None`:
/// the caller makes its copy as before. Nothing at all where no pool
/// exists.
pub(crate) fn place(start: u64, len: u64, gpu_written: bool) -> Option<crate::inplace::Placed> {
    if !crate::rebar_pool::any() {
        return None;
    }
    let decision = decide_with(
        asked(),
        start,
        len,
        gpu_written,
        |at, n| crate::rebar_pool::overlaps(at as usize, n as usize),
        crate::rebar_pool::contains,
    );
    match decision {
        Decision::Own(outcome) => {
            noted(outcome, len);
            None
        }
        Decision::Try => match crate::port::place_for(start, len, false) {
            Some(placed) if placed.backing == crate::inplace::PlacementBacking::RebarPool => {
                noted(Outcome::Served, len);
                Some(placed)
            }
            // (Not the pool's: let go, and the copy is made as before.)
            _ => {
                noted(Outcome::Refused, len);
                None
            }
        },
    }
}

/// The line's text for counts `now` (since the start) and `last` (at the
/// line before), over `frames` frames.
pub(crate) fn line_text(on: bool, now: &[u64; 2 * OUTCOMES], last: &[u64; 2 * OUTCOMES], frames: f64) -> String {
    let n = |o: Outcome| now[2 * o as usize];
    let mb = |o: Outcome| now[2 * o as usize + 1] as f64 / 1e6;
    let made: u64 = (1..OUTCOMES).map(|i| now[2 * i]).sum();
    let made_mb: f64 = (1..OUTCOMES).map(|i| now[2 * i + 1]).sum::<u64>() as f64 / 1e6;
    let made_before: u64 = (1..OUTCOMES).map(|i| last[2 * i]).sum();
    let per = |a: u64, b: u64| a.saturating_sub(b) as f64 / frames.max(1.0);
    format!(
        "DARNER_PORTED_USE_POOL={}: the port's copies of title buffers (buffer objects, memory the GPU owns) since the \
         start: {} served from a ReBAR pool ({:.1} MB of card buffers not made, the pool's buffer bound at their offset), {} \
         made a card buffer of their own ({:.1} MB): outside the pools {} ({:.1} MB), the GPU writes them (taken \
         buffers) {} ({:.1} MB), across a pool's edge {} ({:.1} MB), refused by the pool {} ({:.1} MB), switched off {} \
         ({:.1} MB); per frame {:.2} served, {:.2} made",
        u8::from(on),
        n(Outcome::Served),
        mb(Outcome::Served),
        made,
        made_mb,
        n(Outcome::NotInPool),
        mb(Outcome::NotInPool),
        n(Outcome::GpuWritten),
        mb(Outcome::GpuWritten),
        n(Outcome::Straddles),
        mb(Outcome::Straddles),
        n(Outcome::Refused),
        mb(Outcome::Refused),
        n(Outcome::Off),
        mb(Outcome::Off),
        per(n(Outcome::Served), last[0]),
        per(made, made_before),
    )
}

/// The frame-rate line's part: said where a pool exists and the port made
/// or served any copy.
pub(crate) fn log(frames: f64) {
    if !crate::rebar_pool::any() {
        return;
    }
    let now: [u64; 2 * OUTCOMES] = std::array::from_fn(|i| STATS[i].load(Relaxed));
    if now.iter().step_by(2).all(|&n| n == 0) {
        return;
    }
    static LAST: Mutex<[u64; 2 * OUTCOMES]> = Mutex::new([0; 2 * OUTCOMES]);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    tracing::info!("{}", line_text(asked(), &now, &last, frames));
    *last = now;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One pool of 2 MiB-aligned card memory the CPU maps: `[POOL, POOL + 64 MiB)`.
    const POOL: u64 = 0xd4940_0000;
    const END: u64 = POOL + (64 << 20);

    fn overlaps(at: u64, n: u64) -> bool {
        at < END && POOL < at + n.max(1)
    }

    fn contains(at: u64, n: u64) -> bool {
        at >= POOL && at + n <= END
    }

    fn decide(on: bool, start: u64, len: u64, gpu: bool) -> Decision {
        decide_with(on, start, len, gpu, overlaps, contains)
    }

    #[test]
    fn a_buffer_object_inside_a_pool_is_served_from_it() {
        assert_eq!(decide(true, POOL + 0x1_2340, 0x800, false), Decision::Try);
        // Its last page reaching the pool's end exactly.
        assert_eq!(decide(true, END - 0x100, 0x100, false), Decision::Try);
    }

    #[test]
    fn memory_the_gpu_writes_keeps_its_own_copy() {
        assert_eq!(decide(true, POOL + 0x10_0000, 0x1000, true), Decision::Own(Outcome::GpuWritten));
    }

    #[test]
    fn a_buffer_across_a_pools_edge_keeps_its_own_copy() {
        assert_eq!(decide(true, END - 0x100, 0x200, false), Decision::Own(Outcome::Straddles));
        assert_eq!(decide(true, POOL - 0x100, 0x200, false), Decision::Own(Outcome::Straddles));
    }

    #[test]
    fn a_buffer_outside_the_pools_keeps_its_own_copy() {
        assert_eq!(decide(true, 0x1_0000_0000, 0x1000, false), Decision::Own(Outcome::NotInPool));
        assert_eq!(decide(true, 0x1_0000_0000, 0x1000, true), Decision::Own(Outcome::NotInPool));
        assert_eq!(decide(true, POOL, 0, false), Decision::Own(Outcome::NotInPool));
    }

    #[test]
    fn switched_off_every_copy_is_made_as_before() {
        assert_eq!(decide(false, POOL + 0x1_0000, 0x800, false), Decision::Own(Outcome::Off));
        // (Outside the pools it is counted as outside them, whatever the switch.)
        assert_eq!(decide(false, 0x1000_0000, 0x800, false), Decision::Own(Outcome::NotInPool));
    }

    #[test]
    fn a_range_past_the_address_space_is_not_placed() {
        assert_eq!(
            decide_with(true, u64::MAX - 0x10, 0x8, false, |_, _| true, |_, _| true),
            Decision::Own(Outcome::Straddles)
        );
    }

    #[test]
    fn the_line_counts_served_and_made_by_why() {
        let mut now = [0u64; 2 * OUTCOMES];
        let mut put = |o: Outcome, n: u64, bytes: u64| {
            now[2 * o as usize] = n;
            now[2 * o as usize + 1] = bytes;
        };
        put(Outcome::Served, 3300, 1_000_000_000);
        put(Outcome::NotInPool, 2000, 200_000_000);
        put(Outcome::GpuWritten, 900, 300_000_000);
        let mut last = [0u64; 2 * OUTCOMES];
        last[0] = 3200;
        last[2 * Outcome::NotInPool as usize] = 1900;
        let text = line_text(true, &now, &last, 10.0);
        assert!(text.starts_with("DARNER_PORTED_USE_POOL=1:"), "{text}");
        assert!(text.contains("3300 served from a ReBAR pool (1000.0 MB"), "{text}");
        assert!(text.contains("2900 made a card buffer of their own (500.0 MB)"), "{text}");
        assert!(text.contains("outside the pools 2000 (200.0 MB)"), "{text}");
        assert!(text.contains("the GPU writes them (taken buffers) 900 (300.0 MB)"), "{text}");
        assert!(text.contains("per frame 10.00 served, 100.00 made"), "{text}");
    }

    #[test]
    fn counts_are_on_64_kib() {
        let before = STATS[2 * Outcome::Refused as usize + 1].load(Relaxed);
        noted(Outcome::Refused, 1);
        noted(Outcome::Refused, (64 << 10) + 1);
        assert_eq!(STATS[2 * Outcome::Refused as usize + 1].load(Relaxed) - before, 3 * (64 << 10));
    }
}
