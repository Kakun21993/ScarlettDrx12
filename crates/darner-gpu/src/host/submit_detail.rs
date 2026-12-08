//! Opt-in timings inside the submission lock and list steps.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;

#[derive(Clone, Copy)]
pub(super) enum Phase {
    Lock,
    WaitSent,
    HeapOrder,
    EarlyBookkeeping,
    Deferred,
    Preludes,
    Open,
    Hoist,
    Tail,
    SerialRefresh,
}

static NS: [AtomicU64; Phase::SerialRefresh as usize + 1] =
    [const { AtomicU64::new(0) }; Phase::SerialRefresh as usize + 1];

pub(crate) fn on() -> bool {
    crate::asked_for!("DARNER_SUBMIT_DETAIL")
}

/// Whether the heap pass's slots are told apart too (`DARNER_SUBMIT_DETAIL_SLOTS=1`,
/// with the other one): it costs the pass some 2 ms, which the waits for it
/// in the other figures then hold.
pub(crate) fn slots() -> bool {
    on() && crate::asked_for!("DARNER_SUBMIT_DETAIL_SLOTS")
}

pub(super) fn elapsed(started: Option<Instant>) -> u64 {
    started.map_or(0, |at| at.elapsed().as_nanos() as u64)
}

pub(super) fn add(phase: Phase, ns: u64) {
    if ns != 0 {
        NS[phase as usize].fetch_add(ns, Relaxed);
    }
}

/// Count a list phase's overhead without refreshes it flushed inline.
pub(super) fn list_phase(phase: Phase, started: Option<Instant>, refresh_at_start: u64, refresh_now: u64) {
    add(phase, elapsed(started).saturating_sub(refresh_now - refresh_at_start));
}

pub(super) fn line(frames: f64) {
    if !on() {
        return;
    }
    let ms = |phase: Phase| NS[phase as usize].swap(0, Relaxed) as f64 / (1e6 * frames);
    tracing::info!(
        frames,
        lock_acquire_ms = ms(Phase::Lock),
        wait_sent_ms = ms(Phase::WaitSent),
        heap_order_ms = ms(Phase::HeapOrder),
        early_bookkeeping_ms = ms(Phase::EarlyBookkeeping),
        deferred_without_refresh_ms = ms(Phase::Deferred),
        preludes_without_refresh_ms = ms(Phase::Preludes),
        open_without_refresh_ms = ms(Phase::Open),
        hoist_ms = ms(Phase::Hoist),
        tail_without_refresh_ms = ms(Phase::Tail),
        serial_refresh_ms = ms(Phase::SerialRefresh),
        "submission detail per frame"
    );
    waits_line(frames);
    front_line(frames);
    heap_line();
}

/// What `Batch::refresh_front` counts and times on the submitting thread:
/// calls, touches, spans, entries left after the sift, textures due; then
/// nanoseconds building the lists, filling the dirty list serially, sifting,
/// the copies, asking ahead.
#[derive(Clone, Copy)]
pub(super) enum Front {
    Calls,
    Touches,
    Spans,
    Dirty,
    Due,
    List,
    Fill,
    Sift,
    Copy,
    Ahead,
}

static FRONT: [AtomicU64; Front::Ahead as usize + 1] = [const { AtomicU64::new(0) }; Front::Ahead as usize + 1];

pub(super) fn front(which: Front, n: u64) {
    if n != 0 {
        FRONT[which as usize].fetch_add(n, Relaxed);
    }
}

/// What the copies of `refresh_front` were by class
/// (`Shadow::refresh_class`): copies, nanoseconds of all threads, bytes of
/// their ranges, bytes taken, copies of which nothing was taken.
static COPIED: [[AtomicU64; 5]; 8] = [const { [const { AtomicU64::new(0) }; 5] }; 8];

pub(super) fn front_copied(class: usize, ns: u64, range: u64, copied: u64) {
    for (sum, n) in COPIED[class].iter().zip([1, ns, range, copied, u64::from(copied == 0)]) {
        sum.fetch_add(n, Relaxed);
    }
}

fn copied_line(frames: f64) {
    const NAMES: [&str; 8] = [
        "not known yet",
        "watched",
        "guarded",
        "not tracked",
        "not known yet, shaders wrote",
        "watched, shaders wrote",
        "guarded, shaders wrote",
        "not tracked, shaders wrote",
    ];
    let mut said = String::new();
    for (name, sums) in NAMES.iter().zip(&COPIED) {
        let s: [f64; 5] = std::array::from_fn(|i| sums[i].swap(0, Relaxed) as f64 / frames);
        if s[0] > 0.0 {
            said += &format!(
                "; {name}: {:.0} copies ({:.0} took nothing), {:.2} ms, {:.1} MB of ranges, {:.2} MB taken",
                s[0],
                s[4],
                s[1] / 1e6,
                s[2] / (1 << 20) as f64,
                s[3] / (1 << 20) as f64
            );
        }
    }
    tracing::info!("refreshes in front by kind per frame (time of all threads){said}");
}

fn front_line(frames: f64) {
    copied_line(frames);
    let n = |which: Front| FRONT[which as usize].swap(0, Relaxed) as f64 / frames;
    let ms = |which: Front| n(which) / 1e6;
    tracing::info!(
        calls = n(Front::Calls),
        touches = n(Front::Touches),
        spans = n(Front::Spans),
        dirty_after_sift = n(Front::Dirty),
        due = n(Front::Due),
        list_ms = ms(Front::List),
        fill_ms = ms(Front::Fill),
        sift_ms = ms(Front::Sift),
        copy_ms = ms(Front::Copy),
        ahead_ms = ms(Front::Ahead),
        "refreshes in front detail per frame"
    );
}

/// Submissions that came to the heap order's wait with no pass open, with
/// one their lists may have skipped, and with one they cannot have: how
/// many, and the nanoseconds in the wait.
static WAITS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

pub(super) fn heap_waited(open: bool, needed: bool, ns: u64) {
    let kind = match (open, needed) {
        (false, _) => 0,
        (true, true) => 1,
        (true, false) => 2,
    };
    WAITS[kind].fetch_add(1, Relaxed);
    WAITS[kind + 3].fetch_add(ns, Relaxed);
}

fn waits_line(frames: f64) {
    let w: [f64; 6] = std::array::from_fn(|i| WAITS[i].swap(0, Relaxed) as f64 / frames);
    tracing::info!(
        none_open = w[0],
        needed = w[1],
        needless = w[2],
        none_open_ms = w[3] / 1e6,
        needed_ms = w[4] / 1e6,
        needless_ms = w[5] / 1e6,
        "heap order waits per frame"
    );
}

/// Of the heap's buffer passes (`crate::draw`): nanoseconds from the list
/// that began one to its thread taking it up, waiting for the sweep's lock,
/// gathering the slots, looking at them, noting what they show, the copies'
/// spans, the rest; passes, slots, views.
static HEAP: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];

/// The pass's thread takes up what a list began at `begun`.
pub(crate) fn heap_pass_begins(begun: Option<Instant>) {
    if begun.is_some() {
        HEAP[0].fetch_add(elapsed(begun), Relaxed);
    }
}

pub(crate) fn heap_pass(slots: u64, views: u64, parts: [std::time::Duration; 6]) {
    for (sum, part) in HEAP[1..7].iter().zip(parts) {
        sum.fetch_add(part.as_nanos() as u64, Relaxed);
    }
    for (sum, n) in HEAP[7..].iter().zip([1, slots, views]) {
        sum.fetch_add(n, Relaxed);
    }
}

/// Who put a slot on the changed list (`HostHeap::note_buffer_at`): the
/// pass's own look, a draw or another maker, a title write of a buffer view,
/// a slot that stopped being one. Counted when it was put there.
static CHANGED_BY: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

pub(crate) fn changed_by(which: usize) {
    CHANGED_BY[which].fetch_add(1, Relaxed);
}

/// Of the passes that were not of all slots: passes; slots of the changed
/// list, of the rota part, in both; then, for each of rota and changed, the
/// slots by what the look did (in a table, made from the record already,
/// made, no record to make it from) and the nanoseconds it took, summed over
/// threads; then by what it found against what the slot held (none and none,
/// none now, the same, new, another); then the nanoseconds of `buffer_copy`
/// within the looks.
static SLOTS: [AtomicU64; 32] = [const { AtomicU64::new(0) }; 32];

/// One pass's lists: changed, rota, both.
pub(crate) fn heap_slots_found(lists: [u64; 3], found: &[[u64; 5]; 2]) {
    for (sum, n) in SLOTS[..4].iter().zip([1, lists[0], lists[1], lists[2]]) {
        sum.fetch_add(n, Relaxed);
    }
    for (sum, n) in SLOTS[20..30].iter().zip(found.iter().flatten()) {
        sum.fetch_add(*n, Relaxed);
    }
}

/// A chunk's looks, for [rota, changed]: `find`, the nanoseconds in
/// `buffer_copy`.
pub(crate) fn heap_slots_looked(counts: &[[u64; 4]; 2], ns: &[[u64; 4]; 2], find: [u64; 2]) {
    for (sum, n) in SLOTS[4..12].iter().zip(counts.iter().flatten()) {
        sum.fetch_add(*n, Relaxed);
    }
    for (sum, n) in SLOTS[12..20].iter().zip(ns.iter().flatten()) {
        sum.fetch_add(*n, Relaxed);
    }
    for (sum, n) in SLOTS[30..].iter().zip(find) {
        sum.fetch_add(n, Relaxed);
    }
}

fn heap_slots_line() {
    let s: [f64; 32] = std::array::from_fn(|i| SLOTS[i].swap(0, Relaxed) as f64);
    let by: [f64; 4] = std::array::from_fn(|i| CHANGED_BY[i].swap(0, Relaxed) as f64);
    if s[0] == 0.0 {
        return;
    }
    let per = |n: f64| n / s[0];
    let us = |n: f64| n / s[0] / 1e3;
    tracing::info!(
        passes = s[0],
        changed_list = per(s[1]),
        rota_list = per(s[2]),
        overlap = per(s[3]),
        by_pass_look = per(by[0]),
        by_maker = per(by[1]),
        by_title_write = per(by[2]),
        by_removed = per(by[3]),
        rota_tabled = per(s[4]),
        rota_current = per(s[5]),
        rota_made = per(s[6]),
        rota_no_record = per(s[7]),
        rota_tabled_us = us(s[12]),
        rota_current_us = us(s[13]),
        rota_made_us = us(s[14]),
        rota_no_record_us = us(s[15]),
        rota_find_us = us(s[30]),
        rota_none = per(s[20]),
        rota_gone = per(s[21]),
        rota_same = per(s[22]),
        rota_new = per(s[23]),
        rota_moved = per(s[24]),
        changed_tabled = per(s[8]),
        changed_current = per(s[9]),
        changed_made = per(s[10]),
        changed_no_record = per(s[11]),
        changed_tabled_us = us(s[16]),
        changed_current_us = us(s[17]),
        changed_made_us = us(s[18]),
        changed_no_record_us = us(s[19]),
        changed_find_us = us(s[31]),
        changed_none = per(s[25]),
        changed_gone = per(s[26]),
        changed_same = per(s[27]),
        changed_new = per(s[28]),
        changed_moved = per(s[29]),
        "heap buffer pass slots per pass"
    );
}

fn heap_line() {
    let h: [f64; 10] = std::array::from_fn(|i| HEAP[i].swap(0, Relaxed) as f64);
    if h[7] == 0.0 {
        heap_slots_line();
        return;
    }
    let ms = |i: usize| h[i] / h[7] / 1e6;
    tracing::info!(
        passes = h[7],
        slots = h[8] / h[7],
        views = h[9] / h[7],
        queued_ms = ms(0),
        sweep_lock_ms = ms(1),
        gather_ms = ms(2),
        look_ms = ms(3),
        note_ms = ms(4),
        spans_ms = ms(5),
        holes_ms = ms(6),
        "heap buffer pass detail per pass"
    );
    heap_slots_line();
}
