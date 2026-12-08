//! The port source's constants: the title's graphics heap fed in the card's
//! memory, and a table's constant view read in it where it lies
//! (`DARNER_PORTED_CORE_CONST=1`; off by default, and with it off nothing
//! here is reached and every path below answers as before).
//!
//! What the title does: its ring of constants, its transient pool and its
//! frame heaps are one buffer of some 174 MB in its graphics heap. It
//! writes a draw's constants there on the CPU and says so (a kick, a flip,
//! a write-back, a material set: `apps/darner` `heap_events`), and does not
//! write a byte again while lists that read it are still to run.
//!
//! What the layer did: a host copy of that buffer kept up to date by the
//! write watch (or its twin, `crate::heap_twin`), and every constant view of
//! a table that is not on 256 bytes of the host's buffer copied afresh into
//! upload memory at each submission, in a table made afresh for the draw
//! (`crate::draw`, `HostList::constants_held`).
//!
//! What the port source does, and what is done here with the switch on:
//! - The heap is fed (`crate::heapfeed`): one buffer in the card's memory,
//!   the layer's only copy of it. The bytes of each range the title states
//!   written are taken into upload memory at that moment, on the title's
//!   thread, and a copy of them into the card buffer is queued. Nothing is
//!   watched, compared or fetched back for it.
//! - The copies queued when the title submits go up ahead of that
//!   submission's lists and behind every earlier one's ([`taken`],
//!   [`pending`], `crate::host`'s `fed_send`): a list reads the bytes that
//!   were announced before it was submitted, as the console's GPU does.
//! - A table's constant view in the fed heap is bound in the card buffer
//!   where it lies ([`table_constant`]): on 256 bytes with room for the
//!   view as a constant buffer view (the title's uploads are made to
//!   allocate on 256 bytes, `apps/darner` `hooks::constant_uploads`); with
//!   constants read as raw bytes (`crate::port_cbv`, the counterpart here of
//!   the port source's heap view) on any 16 bytes. Nothing is copied or
//!   filled at submission for it, and a table whose constant views all lie
//!   so is not made afresh for the draw: it is mirrored at its place like a
//!   table without constants.
//!
//! The twin of the graphics heap (`DARNER_HEAP_TWIN`) is another way of
//! doing the same and is left off with this on (`crate::heap_twin::asked`).
//!
//! Where the copy-queue relay goes: `crate::host`'s `fed_send` is the one
//! place that hands the copies to a queue. Today it uses the transport of
//! `host/heapfeed.rs` (the copy queue waits for the drawing queue, and the
//! drawing queue for it). The port source's `Host::copy_send` and
//! `Host::behind_copies` take its place there.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

use crate::descriptor::View;
use crate::heapfeed::Queued;

/// `DARNER_PORTED_CORE_CONST=1`, read once.
pub fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("DARNER_PORTED_CORE_CONST").is_some_and(|v| v == "1");
        if on {
            tracing::info!(
                "DARNER_PORTED_CORE_CONST=1: the title's graphics heap is fed in the card's memory from what the title states written, and tables' constant views in it are bound where they lie"
            );
        }
        on
    })
}

/// Since the last line: sends, their copies, their bytes, their lists;
/// tables' constant views bound in the fed heap as constant buffer views, as
/// raw views; those in the fed heap that could not be (off 256 or 16 bytes,
/// or no room) and were copied as before; tables with constant views left
/// at their place.
static STATS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
const SENDS: usize = 0;
const BOUND: usize = 4;
const BOUND_RAW: usize = 5;
const COPIED: usize = 6;
const TABLES: usize = 7;

/// The copies of one title submission: taken when it was submitted, to go up
/// ahead of its lists.
pub(crate) struct Taken<T> {
    number: u64,
    pub(crate) copies: T,
}

/// Submissions' copies in the order of the submissions, until each is sent.
pub(crate) struct Pending<T>(VecDeque<Taken<T>>);

impl<T> Pending<T> {
    pub(crate) const fn new() -> Self {
        Self(VecDeque::new())
    }

    /// The copies taken at submission `number` (numbers only grow).
    pub(crate) fn push(&mut self, number: u64, copies: T) {
        self.0.push_back(Taken { number, copies });
    }

    /// Those of every submission up to `number`, in order: what must be on
    /// the card before submission `number`'s lists run. Those of later
    /// submissions stay (their bytes were announced after `number` was
    /// submitted, and may be bytes its lists must not read yet).
    pub(crate) fn through(&mut self, number: u64) -> Vec<T> {
        let mut out = Vec::new();
        while self.0.front().is_some_and(|t| t.number <= number) {
            out.extend(self.0.pop_front().map(|t| t.copies));
        }
        out
    }
}

/// The fed heap's copies of one submission and the card buffer they go to.
pub(crate) struct Copies {
    pub(crate) queued: Vec<Queued>,
    pub(crate) to: ID3D12Resource,
}

// SAFETY: D3D12 resources are free-threaded; the copies pass from the
// submitting thread to the sending one under `PENDING`'s lock.
unsafe impl Send for Copies {}

static PENDING: Mutex<Pending<Copies>> = Mutex::new(Pending::new());

/// The title submits submission `number` (under the submission lock, where
/// the number is given): the fed heap's copies queued so far are its own
/// and every earlier one's, and are taken for it.
pub(crate) fn taken(number: u64) {
    if !on() || !crate::heapfeed::queued() {
        return;
    }
    if let Some((queued, to)) = crate::heapfeed::take_for_send(number) {
        PENDING.lock().unwrap_or_else(|e| e.into_inner()).push(number, Copies { queued, to });
    }
}

/// What must go up ahead of submission `number`'s lists ([`Pending::through`]).
pub(crate) fn pending(number: u64) -> Vec<Copies> {
    if !on() {
        return Vec::new();
    }
    PENDING.lock().unwrap_or_else(|e| e.into_inner()).through(number)
}

/// A send of `copies` copies, `bytes` bytes, in `lists` lists went out.
pub(crate) fn sent(copies: u64, bytes: u64, lists: u64) {
    STATS[SENDS].fetch_add(1, Relaxed);
    STATS[SENDS + 1].fetch_add(copies, Relaxed);
    STATS[SENDS + 2].fetch_add(bytes, Relaxed);
    STATS[SENDS + 3].fetch_add(lists, Relaxed);
}

/// The copies `spans` (offset in the card buffer, bytes), in the order
/// their bytes were taken, as runs: ranges of indices, in order. A copy
/// that writes a byte an earlier copy of its run writes begins the next
/// run, so that no two copies of one list write the same byte and the later
/// bytes are written last (the port source's `copy_runs`, without its
/// regrouping: a run here is a stretch of the order as it is).
pub(crate) fn runs(spans: &[(u64, u64)]) -> Vec<std::ops::Range<usize>> {
    let mut out = Vec::new();
    let mut from = 0;
    // The bytes the run writes so far: start -> end, apart from one another.
    let mut written = std::collections::BTreeMap::<u64, u64>::new();
    for (i, &(at, len)) in spans.iter().enumerate() {
        if len == 0 {
            continue;
        }
        let end = at.saturating_add(len);
        let touches = written.range(..end).next_back().is_some_and(|(_, &e)| e > at);
        if touches {
            out.push(from..i);
            from = i;
            written.clear();
        }
        written.insert(at, end);
    }
    if from < spans.len() {
        out.push(from..spans.len());
    }
    out
}

/// How a constant view is bound in the fed heap's card buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Bind {
    /// A constant buffer view at its host address (on 256 bytes, with room
    /// for the view's whole 256s).
    View,
    /// A raw view of its bytes in the raw twin of its slot (on 16 bytes;
    /// shaders translated to read constants raw).
    Raw,
}

/// How a constant view of `size` bytes at host address `gpu`, with `room`
/// bytes of its buffer from there on, is bound where it lies; `raw`:
/// shaders read constants as raw bytes. `None`: it is copied as before.
/// (The port source's `table_constants`, its fed heap's part: the heap view
/// takes any 16 bytes, a view of the card buffer 256 with the view's room.)
pub(crate) fn bind(gpu: u64, room: u64, size: u32, raw: bool) -> Option<Bind> {
    if size == 0 {
        return None;
    }
    if raw {
        return (gpu.is_multiple_of(16) && room >= 4).then_some(Bind::Raw);
    }
    // (At most the 64 KiB a host view shows, as `descriptor::host` cuts it.)
    let want = u64::from(size.min(64 << 10)).next_multiple_of(256);
    (gpu.is_multiple_of(256) && room >= want).then_some(Bind::View)
}

/// A table's constant view of `size` bytes at title `address`, if it lies in
/// the fed heap and is bound there: the card buffer, its host address and
/// how. `None`: not in the fed heap (or the switch is off), or not bindable
/// where it lies (counted; copied as before).
pub(crate) fn table_constant(address: u64, size: u32) -> Option<(&'static ID3D12Resource, u64, Bind)> {
    if !on() {
        return None;
    }
    let fed = crate::heapfeed::copy_holding(address, u64::from(size))?;
    let gpu = fed.gpu(address);
    match bind(gpu, fed.room(address), size, crate::port_cbv::on()) {
        Some(how) => Some((&fed.buffer, gpu, how)),
        None => {
            STATS[COPIED].fetch_add(1, Relaxed);
            None
        }
    }
}

/// Whether `view` is a constant view bound in the fed heap where it lies
/// ([`table_constant`]): nothing of it is brought up to date for a draw.
pub(crate) fn direct(view: &View) -> bool {
    matches!(view, &View::Constant(address, size) if table_constant(address, size).is_some())
}

/// A constant view was bound in the fed heap for a table made afresh.
pub(crate) fn bound(how: Bind) {
    STATS[if how == Bind::Raw { BOUND_RAW } else { BOUND }].fetch_add(1, Relaxed);
}

/// A table with constant views was left at its place (all of them lie in
/// the fed heap, bound there).
pub(crate) fn table_left() {
    STATS[TABLES].fetch_add(1, Relaxed);
}

/// For the frame-rate line.
pub(crate) fn log(frames: f64) {
    if !on() {
        return;
    }
    let s = STATS.each_ref().map(|s| s.swap(0, Relaxed) as f64 / frames);
    tracing::info!(
        "the port source's constants (DARNER_PORTED_CORE_CONST=1), per frame: the fed graphics heap {} ({:.1} sends of {:.0} copies, {:.2} MB, {:.1} lists); \
         {:.0} tables with constant views left at their place; in tables made afresh {:.0} constant views bound in the fed heap as views and {:.0} raw; \
         {:.0} in the fed heap copied as before (off {} bytes, or no room)",
        if crate::heapfeed::made() { "is made" } else if crate::heapfeed::on() { "is not made yet" } else { "is NOT fed (see the warning at its first ask)" },
        s[SENDS],
        s[SENDS + 1],
        s[SENDS + 2] / 1048576.0,
        s[SENDS + 3],
        s[TABLES],
        s[BOUND],
        s[BOUND_RAW],
        s[COPIED],
        if crate::port_cbv::on() { 16 } else { 256 },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A submission's copies go up ahead of its lists and behind those of
    /// every earlier submission; those taken for later ones wait.
    #[test]
    fn copies_go_up_with_the_submission_they_were_taken_at() {
        let mut p = Pending::new();
        p.push(3, "a");
        p.push(4, "b");
        p.push(7, "c");
        assert!(p.through(2).is_empty());
        assert_eq!(p.through(3), ["a"]);
        // A submission that took nothing sends what earlier ones left.
        assert_eq!(p.through(6), ["b"]);
        assert!(p.through(6).is_empty());
        assert_eq!(p.through(9), ["c"]);
        p.push(10, "d");
        p.push(11, "e");
        assert_eq!(p.through(11), ["d", "e"]);
    }

    /// A copy over bytes an earlier one of the run writes begins a run.
    #[test]
    fn a_copy_over_earlier_bytes_begins_the_next_run() {
        assert!(runs(&[]).is_empty());
        assert_eq!(runs(&[(0, 16)]), [0..1]);
        // Apart, and touching end to start: one run.
        assert_eq!(runs(&[(0, 16), (64, 16), (16, 48)]), [0..3]);
        // The third writes a byte of the first.
        assert_eq!(runs(&[(0, 16), (64, 16), (8, 16), (128, 4)]), [0..2, 2..4]);
        // Each over the one before.
        assert_eq!(runs(&[(0, 16), (0, 16), (4, 4)]), [0..1, 1..2, 2..3]);
        // Inside an earlier one, and around one.
        assert_eq!(runs(&[(0, 256), (32, 16)]), [0..1, 1..2]);
        assert_eq!(runs(&[(32, 16), (0, 256)]), [0..1, 1..2]);
        // An empty copy writes nothing.
        assert_eq!(runs(&[(0, 16), (0, 0), (16, 16)]), [0..3]);
    }

    /// A view is bound where it lies on 256 bytes with its room; raw, on 16.
    #[test]
    fn a_constant_view_is_bound_on_256_bytes_or_raw_on_16() {
        assert_eq!(bind(0x1000, 0x1000, 48, false), Some(Bind::View));
        assert_eq!(bind(0x1010, 0x1000, 48, false), None);
        // No room for the view's whole 256s.
        assert_eq!(bind(0x1000, 255, 48, false), None);
        assert_eq!(bind(0x1000, 256, 256, false), Some(Bind::View));
        assert_eq!(bind(0x1000, 256, 257, false), None);
        // A view is cut at 64 KiB.
        assert_eq!(bind(0x1000, 64 << 10, 1 << 20, false), Some(Bind::View));
        assert_eq!(bind(0x1010, 0x1000, 48, true), Some(Bind::Raw));
        assert_eq!(bind(0x1004, 0x1000, 48, true), None);
        assert_eq!(bind(0x1010, 0, 48, true), None);
        assert_eq!(bind(0x1000, 0x1000, 0, false), None);
        assert_eq!(bind(0x1000, 0x1000, 0, true), None);
    }

    /// Off (tests do not set the switch): nothing is taken, pending or bound.
    #[test]
    fn off_nothing_is_reached() {
        if !on() {
            taken(1);
            assert!(pending(u64::MAX).is_empty());
            assert!(table_constant(0x34e1_0000, 64).is_none());
            assert!(!direct(&View::Constant(0x34e1_0000, 64)));
        }
    }
}
