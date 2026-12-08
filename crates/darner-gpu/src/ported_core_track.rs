//! `DARNER_PORTED_CORE_TRACK=1` (off by default): the port source's way of
//! finding the title's writes, where it does less than Darner's. A module of
//! `watch.rs`'s (it reads the journal). Two things.
//!
//! **A submission's asking is made run by run, with nothing asked about
//! reservations** ([`plain_runs`]). The port source joins the ranges that
//! lie close, asks the kernel about each run whole, and where the kernel
//! refuses a run (it crosses a reservation, or holds memory that is not
//! write-watched) asks its two halves, and theirs. Darner first cuts the
//! ranges at the reservations' ends, which it learns by walking each
//! reservation's regions with `VirtualQuery`; what it learns is dropped
//! whenever title memory changes hands. With the title streaming that is
//! every frame, and a reservation of gigabytes whose blocks are guarded has
//! thousands of regions: one bench run (the port profile, the city route)
//! showed 9,144 to 11,796 region queries a frame, 62 to 85 ms of the 72 to
//! 93 ms "asking the write watch", against 8 to 9 ms in the kernel's own
//! askings (880 to 1,040 calls). With the switch the walk is not made
//! (as `DARNER_ASK_BY_RES=0`); a refused run costs one failed call, is
//! remembered while the memory stays as it is (`DARNER_REFUSED_KEEP`), and
//! is asked by halves.
//!
//! **The memory classes the title's own calls tell of are not asked about
//! at all.**
//!
//! The port source does not watch those classes at all. Its copies of them
//! are made "not watched" and never refreshed, so its one asking per
//! submission leaves them out, no guard is put on them and nothing of them
//! is compared; what the title wrote there is what its hooked calls
//! announce. The classes:
//!
//! - **The fed graphics heap** (`crate::heapfeed`): the title's detoured
//!   writers announce each range they made final ([`announced`], from
//!   `heapfeed::written`), and the layer's own writes there are told the
//!   same way (`heapfeed::layer_wrote`).
//! - **Memory the GPU owns** (`crate::regions::owned`): the alias pool,
//!   which no CPU code writes, and the write-combined heap's taken buffers
//!   (`crate::wcheap`), whose bytes go up at the close of each write lock.
//!   Counted only with `DARNER_PORTED_OWNED=1`: without it this memory has
//!   ordinary copies whose bytes come back from the card into title memory.
//!
//! Darner's copies of such memory already do nothing once they are the port
//! source's kind (`Shadow::owned`). What still asked here is everything
//! else that lies wholly inside such a range and asks as a buffer's copy
//! does: copies made before the range was fed, windows, title memory read
//! by address, the ranges under shader writes that are looked at for the
//! title's bytes. With the switch they are answered from the
//! journal alone ([`told`]): no kernel asking, no guard, no page fault on
//! the title's threads; and a submission's askings leave them out
//! ([`holds`] in the watch's piece lists). The journal has the pages the
//! announcements named, under an asking of their own, as it has the writes
//! of memory of ours (`owner_wrote`).
//!
//! Textures are not answered so (`writes_since`), nor the descriptor
//! heaps' tracked parts (`Tracked`): the announcements are of buffer
//! bytes, and those still ask the kernel or their guards.
//!
//! The second part needs, to have any effect: the heap fed (`heapfeed::on`, which needs the
//! title's hooks, `DARNER_PORTED_HOOKS=1`, and the copies' sends ahead of
//! submissions) for the first class; `DARNER_PORTED_OWNED=1` (and the hooks,
//! for taken buffers) for the second. With neither, [`holds`] is false for
//! every range and nothing changes.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use super::{Journal, KERNEL_PAGE, PAGE, PARTS, WHOLE, WRITTEN_EPOCHS};

/// Whether a submission's ranges are asked run by run, with no walk of the
/// reservations (the module's notes): the switch.
pub(crate) fn plain_runs() -> bool {
    switch()
}

/// Whether the announced classes are left out: the switch.
pub(crate) fn on() -> bool {
    #[cfg(test)]
    if tests::FORCED.load(Relaxed) {
        return true;
    }
    switch()
}

/// The switch, read once.
fn switch() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("DARNER_PORTED_CORE_TRACK").is_some_and(|v| v == "1");
        if on {
            tracing::info!(
                "DARNER_PORTED_CORE_TRACK=1: a submission's write-watch asking is made run by run, by halves where \
                 refused, with no walk of the reservations; the fed graphics heap and memory the GPU owns are left out \
                 of the write watch and the guards, the title's announcements say what was written there"
            );
        }
        on
    })
}

/// Since the start: askings answered from the journal alone ([`told`]),
/// ranges left out of submissions' askings ([`holds`] by way of
/// [`left_out`]), announcements noted and their pages ([`announced`]).
static COUNTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// [`COUNTS`].
#[allow(dead_code)] // for a frame line; read by the tests
pub(crate) fn counts() -> [u64; 4] {
    std::array::from_fn(|i| COUNTS[i].load(Relaxed))
}

/// Whether all of `[start, end)` is memory of an announced class now.
fn in_class(start: usize, end: usize) -> bool {
    #[cfg(test)]
    if tests::held(start, end) {
        return true;
    }
    let len = end - start;
    crate::heapfeed::holds(start as u64, len as u64) || (crate::shadow::ported_owned() && crate::regions::owned(start, len))
}

/// Whether the write watch leaves `[start, end)` alone: the switch is on
/// and all of it is the fed heap's or the GPU's. A range that only meets
/// such memory is asked about as before.
pub(crate) fn holds(start: usize, end: usize) -> bool {
    start < end && on() && in_class(start, end)
}

/// [`holds`], for a submission's askings: counted when it leaves a range out.
pub(crate) fn left_out(start: usize, end: usize) -> bool {
    let out = holds(start, end);
    if out {
        COUNTS[1].fetch_add(1, Relaxed);
    }
    out
}

/// What `watch::writes` says of `[start, end)` where [`holds`]: the pages
/// the journal has as written (what was announced, and what askings found
/// before the range was of its class), under an asking of its own, with
/// nothing asked of the kernel or the guards. `None`: ask as before.
pub(crate) fn told(start: usize, end: usize) -> Option<(u64, Vec<(usize, u64)>)> {
    if !holds(start, end) {
        return None;
    }
    COUNTS[0].fetch_add(1, Relaxed);
    let (first, last) = (start / PAGE, end.div_ceil(PAGE));
    let j = super::journal();
    // (The number is drawn with the journal held, as every asking's: an
    // announcement noted after it has a higher one.)
    let now = super::next_asking();
    Some((now, pages_of(&j, first, last)))
}

/// The journal's pages of `[first, last)`, as `watch::writes` gives them.
fn pages_of(j: &Journal, first: usize, last: usize) -> Vec<(usize, u64)> {
    if j.sync_epochs {
        WRITTEN_EPOCHS.collect_range(first, last)
    } else {
        j.written.range(first..last).map(|(&p, &w)| (p, w)).collect()
    }
}

/// The title announced `[at, at + len)` written (its bytes are in), or the
/// layer wrote it: noted in the journal as found written by an asking of
/// its own, so that what [`told`] answers from now on has it. Also called
/// once over a whole range when it becomes of its class: what the kernel or
/// the guards held of it unasked is not asked for any more.
///
/// Called after the bytes are in, as `owner_wrote`: a copy that drew its
/// asking's number before this one takes the pages again.
pub(crate) fn announced(at: usize, len: usize) {
    if len == 0 || !on() {
        return;
    }
    let mut j = super::journal_mut();
    note(&mut j, at, len);
}

/// [`announced`], on the journal `j`.
fn note(j: &mut Journal, at: usize, len: usize) {
    let (first, last) = (at / PAGE, at.saturating_add(len).div_ceil(PAGE));
    let now = super::next_asking();
    // As in `wrote`: what is copied from now on is copied after this write.
    if j.kept {
        j.ahead_asked = now;
    }
    for page in first..last {
        let (from, to) = (at.max(page * PAGE) - page * PAGE, (at + len).min((page + 1) * PAGE) - page * PAGE);
        let (a, b) = (from / KERNEL_PAGE, to.div_ceil(KERNEL_PAGE));
        let parts = if b - a >= PARTS { WHOLE } else { (((1u32 << (b - a)) - 1) << a) as u16 };
        j.note(page, parts, now);
    }
    COUNTS[2].fetch_add(1, Relaxed);
    COUNTS[3].fetch_add((last - first) as u64, Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;

    /// The switch as on, for this module's tests (other tests' ranges are
    /// in no class, so nothing changes for them).
    pub(super) static FORCED: AtomicBool = AtomicBool::new(false);
    /// Ranges `[start, end)` that count as of a class in tests.
    static HELD: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

    pub(super) fn held(start: usize, end: usize) -> bool {
        HELD.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|&(a, b)| a <= start && end <= b)
    }

    /// A range of a class for the life of the guard.
    struct Class(usize);

    impl Class {
        fn of(start: usize, end: usize) -> Class {
            FORCED.store(true, Relaxed);
            HELD.lock().unwrap_or_else(|e| e.into_inner()).push((start, end));
            Class(start)
        }
    }

    impl Drop for Class {
        fn drop(&mut self) {
            HELD.lock().unwrap_or_else(|e| e.into_inner()).retain(|r| r.0 != self.0);
        }
    }

    /// Write-watched pages of ours: `(address, pages)`.
    fn watched(pages: usize) -> usize {
        use crate::memcalls::sys::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
        const MEM_WRITE_WATCH: u32 = 0x20_0000;
        // SAFETY: a fresh allocation, never freed (no other test gets its addresses).
        let p = unsafe { VirtualAlloc(std::ptr::null(), pages * PAGE, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE) }
            as usize;
        assert_ne!(p, 0);
        p
    }

    #[test]
    fn a_range_of_a_class_is_answered_by_the_announcements_alone() {
        let p = watched(4);
        let (start, end) = (p, p + 4 * PAGE);
        // (The journal may hold pages of other memory that was here.)
        let (none, _) = super::super::writes(start, end, false).expect("watched");
        let new = |w: Vec<(usize, u64)>| w.into_iter().filter(|w| w.1 > none).collect::<Vec<_>>();
        // Before it is of a class: the kernel answers.
        // SAFETY: committed pages of ours.
        unsafe { ((p + 8) as *mut u8).write(1) };
        let (first, found) = super::super::writes(start, end, false).expect("watched");
        assert_eq!(new(found), [(p / PAGE, first)]);
        let _class = Class::of(start, end);
        assert!(holds(start, end) && holds(start + 16, end - 16));
        // A write nobody announced is not found: the kernel is not asked.
        // SAFETY: as above.
        unsafe { ((p + 2 * PAGE + 8) as *mut u8).write(2) };
        let (second, found) = super::super::writes(start, end, false).expect("told");
        assert!(second > first);
        assert_eq!(new(found), [(p / PAGE, first)]);
        assert_eq!(super::super::asked(start, end).map(|a| new(a.1)), Some(vec![(p / PAGE, first)]));
        // Announced: found, under an asking after the one that was answered.
        announced(p + 2 * PAGE + 8, 1);
        let (third, found) = super::super::writes(start, end, false).expect("told");
        let found = new(found);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0], (p / PAGE, first));
        assert!(found[1].0 == p / PAGE + 2 && found[1].1 > second && found[1].1 < third);
        // Only the part announced, where the parts are kept.
        if super::super::parts_on() {
            assert_eq!(super::super::parts_written(&[(p / PAGE + 2, second)]), [1]);
        }
        // A range that only meets the class is asked of the kernel as before.
        assert!(!holds(start, end + PAGE));
    }

    #[test]
    fn a_submissions_asking_leaves_a_class_out() {
        let p = watched(8);
        let class = Class::of(p, p + 4 * PAGE);
        let ranges = [(p, p + PAGE), (p + 2 * PAGE + 100, p + 3 * PAGE), (p + 5 * PAGE, p + 6 * PAGE), (p + 3 * PAGE, p + 5 * PAGE)];
        let before = counts()[1];
        let pieces = super::super::once_pieces(&ranges);
        // The two ranges inside are left out; the one past it and the one
        // that crosses its end are asked.
        assert_eq!(pieces, [(p / PAGE + 3, p / PAGE + 5), (p / PAGE + 5, p / PAGE + 6)]);
        assert!(counts()[1] >= before + 2);
        drop(class);
        assert_eq!(super::super::once_pieces(&ranges).len(), 4);
    }

    #[test]
    fn a_run_across_two_reservations_is_asked_by_halves() {
        // Two reservations: one asking over both is refused, each half answers.
        let (a, b) = (watched(2), watched(2));
        let (a, b) = (a.min(b), a.max(b));
        let mut pieces = vec![(a / PAGE, a / PAGE + 2), (b / PAGE, b / PAGE + 2)];
        let (mut asked, mut written) = (Vec::new(), Vec::new());
        // (Reset: what the journal's other askers left of these pages.)
        super::super::ask_run_all(&pieces, &mut asked, &mut written);
        // SAFETY: committed pages of ours.
        unsafe {
            ((a + 8) as *mut u8).write(1);
            ((b + PAGE + 8) as *mut u8).write(1);
        }
        pieces.sort_unstable();
        let (mut asked, mut written) = (Vec::new(), Vec::new());
        super::super::ask_run_all(&pieces, &mut asked, &mut written);
        assert_eq!(asked, pieces);
        assert_eq!(written, [(a / PAGE, 1), (b / PAGE + 1, 1)]);
    }

    #[test]
    fn off_nothing_is_held_and_nothing_noted() {
        // (No class and the environment's switch unset: as before.)
        let p = watched(1);
        if !on() {
            assert!(!holds(p, p + PAGE));
            assert!(told(p, p + PAGE).is_none());
        }
        assert!(!holds(p, p));
    }

    #[test]
    fn an_announcement_notes_the_parts_it_names() {
        let mut j = Journal {
            written: Default::default(),
            parts: Default::default(),
            ahead: Vec::new(),
            ahead_asked: 0,
            kept: true,
            sync_epochs: false,
        };
        let at = 0x7000_0000 + PAGE - KERNEL_PAGE;
        note(&mut j, at, 2 * KERNEL_PAGE);
        let pages: Vec<usize> = j.written.keys().copied().collect();
        assert_eq!(pages, [0x7000_0000 / PAGE, 0x7000_0000 / PAGE + 1]);
        let now = j.written[&pages[0]];
        // A kept asking's copies count as made after the announcement.
        assert_eq!(j.ahead_asked, now);
        if super::super::parts_on() {
            assert_eq!(j.parts_since(pages[0], now - 1), 1 << (PARTS - 1));
            assert_eq!(j.parts_since(pages[1], now - 1), 1);
        }
        // A whole page: no parts kept.
        note(&mut j, 0x7000_0000, PAGE);
        assert_eq!(j.parts_since(pages[0], 0), WHOLE);
    }
}
