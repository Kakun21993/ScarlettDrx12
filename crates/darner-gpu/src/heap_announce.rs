//! The title's statements that a range of its graphics heap is written
//! (`DARNER_HEAP_ANNOUNCE`; off by default, and only with `DARNER_HEAP_TWIN=1`),
//! heard by detours in the title's own code (`apps/darner` `heap_events.rs`) and
//! kept here for the heap's twin ([`crate::heap_twin`]).
//!
//! The design is CNF-Larp's (<https://git.gtahub.st/recklessfish/CNF-Larp>,
//! GPL-3.0-or-later): `larp-gpu`'s `heapfeed.rs` and `apps/larp`'s
//! `heap_events.rs`, where the announcements feed the heap as a card buffer. Here
//! they say which 4 KiB parts of the twin's range were written, in place of the
//! kernel's write-watch:
//!
//! - `check`: the twin is synced by write-watch as before. At each flip of the
//!   frame heaps ([`flipped`]) the parts write-watch found since the last flip are
//!   compared with those announced (the title's, and Darner's own writes into
//!   title memory, [`layer_wrote`]). Parts written and not announced are counted
//!   by the heap's region they lie in (the transient pool, whose pages of
//!   contexts still recording differ rightly, and the card's own ranges are left
//!   out, as CNF-Larp's check leaves them out); parts announced and not written
//!   too. The counts are the frame line's ([`log`]). Nothing the card reads
//!   changes.
//! - `replace`: a sync copies the parts announced since, not those write-watch
//!   found: no kernel asking. A chunk's first sync (what the title wrote before
//!   any announcement) and a sync after a write of ours whose range is not known
//!   still ask the kernel.
//!
//! What the detours call runs on the title's threads: it takes no lock and
//! allocates nothing (the bits are atomics, made with the twin).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed, Ordering::SeqCst};
use std::sync::{Mutex, OnceLock};

/// The unit announced and compared: the kernel's unit of written pages.
const PART: usize = 4096;

/// What `DARNER_HEAP_ANNOUNCE` asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Off,
    Check,
    Replace,
}

fn parse_level(value: Option<&str>) -> Level {
    match value.map(str::trim) {
        Some("check") => Level::Check,
        Some("replace") => Level::Replace,
        _ => Level::Off,
    }
}

/// `DARNER_HEAP_ANNOUNCE=check` or `=replace`, read once.
pub fn level() -> Level {
    static LEVEL: OnceLock<Level> = OnceLock::new();
    *LEVEL.get_or_init(|| parse_level(std::env::var("DARNER_HEAP_ANNOUNCE").ok().as_deref()))
}

/// What the title's announcement was (for the counts only).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// A cache write-back of cached heap memory.
    WriteBack,
    /// The frame heaps' flip: what was allocated after the write-back job.
    Flip,
    /// A transient page released.
    TransientRelease,
    /// A kept transient page at a kick, up to its cursor.
    TransientKick,
    /// A transient page its context retired and still holds, at the enqueue of
    /// lists that read it.
    TransientRetired,
    /// The material constants pool.
    Material,
    /// The record pool.
    RecordPool,
    /// The instance lists a view's finish job fills (frame heap 5).
    InstanceLists,
}

const EVENTS: usize = 8;

/// A named part of the heap, for the check's counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub name: &'static str,
    pub from: usize,
    pub to: usize,
}

/// One bit per [`PART`] of `[start, end)`.
struct Bits {
    start: usize,
    end: usize,
    words: Box<[AtomicU64]>,
}

impl Bits {
    fn new(start: usize, end: usize) -> Self {
        let parts = (end - start).div_ceil(PART);
        Self { start, end, words: (0..parts.div_ceil(64)).map(|_| AtomicU64::new(0)).collect() }
    }

    /// The parts `[at, at + len)` touches, cut to the range, as `first..end`.
    fn parts(&self, at: usize, len: usize) -> Option<(usize, usize)> {
        let (from, to) = (at.max(self.start), at.saturating_add(len).min(self.end));
        (to > from).then(|| ((from - self.start) / PART, (to - self.start).div_ceil(PART)))
    }

    fn set(&self, at: usize, len: usize) {
        let Some((first, end)) = self.parts(at, len) else { return };
        for p in first..end {
            self.words[p / 64].fetch_or(1 << (p % 64), Relaxed);
        }
    }

    fn get(&self, p: usize) -> bool {
        self.words[p / 64].load(Relaxed) >> (p % 64) & 1 != 0
    }

    /// Takes the bits of `[at, at + len)` (whole words: callers ask for runs of
    /// whole 2 MiB chunks), as the byte runs they mark.
    fn take_runs(&self, at: usize, len: usize) -> Vec<(usize, usize)> {
        let mut runs: Vec<(usize, usize)> = Vec::new();
        let Some((first, end)) = self.parts(at, len) else { return runs };
        for w in first / 64..end.div_ceil(64) {
            let bits = self.words[w].swap(0, Relaxed);
            for k in (0..64).filter(|k| bits >> k & 1 != 0) {
                let from = self.start + (w * 64 + k) * PART;
                let to = (from + PART).min(self.end);
                match runs.last_mut() {
                    Some((_, e)) if *e == from => *e = to,
                    _ => runs.push((from, to)),
                }
            }
        }
        runs
    }

    fn clear(&self) {
        self.words.iter().for_each(|w| w.store(0, Relaxed));
    }
}

/// The bits of one twin: announced since the last sync (replace) or flip
/// (check), and found written by the kernel since the last flip (check).
struct Parts {
    announced: Bits,
    written: Bits,
}

static PARTS: OnceLock<Parts> = OnceLock::new();
/// All detours are placed ([`hooked`]): until then nothing is heard.
static HOOKED: AtomicBool = AtomicBool::new(false);
/// A write of ours into title memory whose range is not known, since the last
/// sync (replace: that sync asks the kernel).
static UNKNOWN: AtomicBool = AtomicBool::new(false);

/// What the flips told: the card's own ranges, the transient pool and the
/// heap's named regions (written on the title's update thread at its flip).
#[derive(Default)]
struct Layout {
    cards: Vec<(usize, usize)>,
    transient: (usize, usize),
    regions: Vec<Region>,
}

static LAYOUT: Mutex<Layout> = Mutex::new(Layout { cards: Vec::new(), transient: (0, 0), regions: Vec::new() });

/// Since the last line: bytes announced by event; flips compared; parts written
/// and not announced, by region (the last one: in no region); parts announced
/// and not written; syncs that copied announced parts, parts copied, syncs that
/// asked the kernel all the same (a chunk's first, or a write of ours somewhere).
static ANNOUNCED: [AtomicU64; EVENTS] = [const { AtomicU64::new(0) }; EVENTS];
static FLIPS: AtomicU64 = AtomicU64::new(0);
static MISSED: Mutex<Vec<(&'static str, u64)>> = Mutex::new(Vec::new());
static EXTRA: AtomicU64 = AtomicU64::new(0);
static REPLACED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
/// Bytes of Darner's own writes into the range.
static LAYER: AtomicU64 = AtomicU64::new(0);

/// The twin is made over `[start, end)` (`crate::heap_twin`).
pub(crate) fn twin_made(start: usize, end: usize) {
    if level() != Level::Off {
        let _ = PARTS.set(Parts { announced: Bits::new(start, end), written: Bits::new(start, end) });
    }
}

/// Whether announcements are heard: asked for, the twin made and every detour
/// placed.
pub fn on() -> bool {
    HOOKED.load(Relaxed) && PARTS.get().is_some()
}

/// The level in force: [`Level::Off`] until [`on`].
pub(crate) fn in_force() -> Level {
    if on() { level() } else { Level::Off }
}

/// A line of the detours' (`apps/darner` `heap_events.rs`, which has no logger of
/// its own): a warning, or with `!warn` a debug line.
pub fn say(warn: bool, line: std::fmt::Arguments<'_>) {
    if warn {
        tracing::warn!("{line}");
    } else {
        tracing::debug!("{line}");
    }
}

/// Every detour is placed (`apps/darner` `heap_events.rs`).
pub fn hooked() {
    if level() != Level::Off {
        HOOKED.store(true, SeqCst);
        tracing::info!(level = ?level(), "the title's announcements of graphics heap writes are heard (DARNER_HEAP_ANNOUNCE)");
    }
}

/// The title stated `[at, at + len)` written. On a title thread: no lock.
pub fn written(at: usize, len: usize, event: Event) {
    let Some(parts) = PARTS.get().filter(|_| HOOKED.load(Relaxed)) else { return };
    parts.announced.set(at, len);
    ANNOUNCED[event as usize].fetch_add(len as u64, Relaxed);
}

/// Darner wrote `[at, at + len)` of title memory (`len` of `usize::MAX`:
/// somewhere): as if announced.
pub(crate) fn layer_wrote(at: usize, len: usize) {
    let Some(parts) = PARTS.get() else { return };
    if len == usize::MAX {
        UNKNOWN.store(true, SeqCst);
        return;
    }
    if parts.announced.parts(at, len).is_some() {
        parts.announced.set(at, len);
        LAYER.fetch_add(len as u64, Relaxed);
    }
}

/// The frame heaps the card alone writes (4 and 5), at a flip.
pub fn cards_own(ranges: &[(usize, usize)]) {
    if on() {
        LAYOUT.lock().unwrap_or_else(|e| e.into_inner()).cards = ranges.to_vec();
    }
}

/// The heap's named parts, at a flip.
pub fn regions(parts: &[Region]) {
    if on() {
        LAYOUT.lock().unwrap_or_else(|e| e.into_inner()).regions = parts.to_vec();
    }
}

/// The transient pool's `[from, to)`, at a flip.
pub fn transient_pool(range: (usize, usize)) {
    if on() {
        LAYOUT.lock().unwrap_or_else(|e| e.into_inner()).transient = range;
    }
}

/// `check`: the kernel found `[at, at + len)` written (a sync's copy).
pub(crate) fn kernel_found(at: usize, len: usize) {
    if in_force() == Level::Check
        && let Some(parts) = PARTS.get()
    {
        parts.written.set(at, len);
    }
}

/// The frame heaps flipped (after the flip's announcements): `check` compares
/// what the kernel found written since the last flip with what was announced,
/// in the parts `used` says the twin keeps up to date (the kernel is asked of
/// those alone).
pub fn flipped() {
    if in_force() != Level::Check {
        return;
    }
    let Some(parts) = PARTS.get() else { return };
    let layout = LAYOUT.lock().unwrap_or_else(|e| e.into_inner());
    let (missed, extra) = compare(parts, &layout, crate::heap_twin::kept_up);
    drop(layout);
    parts.announced.clear();
    parts.written.clear();
    FLIPS.fetch_add(1, Relaxed);
    EXTRA.fetch_add(extra, Relaxed);
    let mut all = MISSED.lock().unwrap_or_else(|e| e.into_inner());
    for (name, n) in missed {
        match all.iter_mut().find(|(m, _)| *m == name) {
            Some((_, total)) => *total += n,
            None => all.push((name, n)),
        }
    }
}

/// Parts written and not announced, by region name ("elsewhere": in none), and
/// the count of parts announced and not written; the transient pool and the
/// card's own ranges left out, and parts `kept(at)` says are not kept up to date.
fn compare(parts: &Parts, layout: &Layout, kept: impl Fn(usize) -> bool) -> (Vec<(&'static str, u64)>, u64) {
    let (w, a) = (&parts.written, &parts.announced);
    let left_out = |at: usize| {
        let (tf, tt) = layout.transient;
        (tf..tt).contains(&at) || layout.cards.iter().any(|&(f, t)| (f..t).contains(&at))
    };
    let mut missed: Vec<(&'static str, u64)> = Vec::new();
    let mut extra = 0;
    for p in 0..w.words.len() * 64 {
        let at = w.start + p * PART;
        if at >= w.end {
            break;
        }
        let (written, announced) = (w.get(p), a.get(p));
        if written == announced || left_out(at) || !kept(at) {
            continue;
        }
        if announced {
            extra += 1;
            continue;
        }
        let name = layout.regions.iter().find(|r| (r.from..r.to).contains(&at)).map_or("elsewhere", |r| r.name);
        match missed.iter_mut().find(|(m, _)| *m == name) {
            Some((_, n)) => *n += 1,
            None => missed.push((name, 1)),
        }
    }
    (missed, extra)
}

/// `replace`: the byte runs to copy for `[from, to)` of the twin, taken from
/// the announced parts; `None`: ask the kernel this time (a write of ours
/// somewhere since the last sync, which every run of this sync then asks for).
pub(crate) fn replacing(from: usize, to: usize, unknown: bool) -> Option<Vec<(usize, usize)>> {
    if in_force() != Level::Replace || unknown {
        if in_force() == Level::Replace {
            REPLACED[2].fetch_add(1, Relaxed);
        }
        return None;
    }
    let runs = PARTS.get()?.announced.take_runs(from, to - from);
    REPLACED[0].fetch_add(1, Relaxed);
    REPLACED[1].fetch_add(runs.iter().map(|(a, b)| ((b - a) / PART) as u64).sum(), Relaxed);
    Some(runs)
}

/// `replace`: a chunk's first sync asks the kernel (what the title wrote before
/// it was kept up to date was never announced).
pub(crate) fn first_sync() {
    if in_force() == Level::Replace {
        REPLACED[2].fetch_add(1, Relaxed);
    }
}

/// Whether a write of ours somewhere came since the last sync (taken).
pub(crate) fn take_unknown() -> bool {
    UNKNOWN.swap(false, SeqCst)
}

/// For the frame line.
pub(crate) fn log(frames: f64) {
    let level = in_force();
    if level == Level::Off {
        return;
    }
    let per = |n: u64| n as f64 / frames.max(1.0);
    let mb: Vec<String> = ANNOUNCED.iter().map(|a| format!("{:.2}", per(a.swap(0, Relaxed)) / 1e6)).collect();
    let layer = per(LAYER.swap(0, Relaxed)) / 1e6;
    match level {
        Level::Check => {
            let flips = FLIPS.swap(0, Relaxed);
            let extra = EXTRA.swap(0, Relaxed);
            let missed = std::mem::take(&mut *MISSED.lock().unwrap_or_else(|e| e.into_inner()));
            let total: u64 = missed.iter().map(|m| m.1).sum();
            let by: Vec<String> = missed.iter().map(|(n, k)| format!("{n} {k}")).collect();
            tracing::info!(
                "heap announcements (DARNER_HEAP_ANNOUNCE=check), MB per frame by event [write-back, flip, transient release, \
                 kick, retired, material, record pool, instance lists] {mb:?}, Darner's own {layer:.2}; over {flips} flips: \
                 4 KiB parts written and not announced {total} ({}), announced and not written {extra}",
                by.join(", ")
            );
        }
        Level::Replace => {
            let r: Vec<u64> = REPLACED.iter().map(|a| a.swap(0, Relaxed)).collect();
            tracing::info!(
                "heap announcements (DARNER_HEAP_ANNOUNCE=replace), MB per frame by event {mb:?}, Darner's own {layer:.2}; \
                 per frame: {:.0} syncs from announcements copying {:.0} parts of 4 KiB, {:.1} that asked the kernel",
                per(r[0]),
                per(r[1]),
                per(r[2])
            );
        }
        Level::Off => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_names_its_levels() {
        assert_eq!(parse_level(None), Level::Off);
        assert_eq!(parse_level(Some("check")), Level::Check);
        assert_eq!(parse_level(Some(" replace ")), Level::Replace);
        assert_eq!(parse_level(Some("1")), Level::Off);
    }

    /// The check counts a part written and not announced by its region, leaves
    /// out the transient pool and the card's own ranges, and counts a part
    /// announced and not written; announced ranges come back as joined runs.
    #[test]
    fn the_check_finds_writes_no_announcement_carried() {
        let start = 0x1000_0000;
        let parts = Parts { announced: Bits::new(start, start + 64 * PART), written: Bits::new(start, start + 64 * PART) };
        let at = |p: usize| start + p * PART;
        // Announced and written: parts 0 and 1 (a range not on part bounds).
        parts.announced.set(at(0) + 100, PART + 10);
        parts.written.set(at(0), 2 * PART);
        // Written, not announced: part 5 (region "pool"), part 9 (none), part 20
        // (the transient pool), part 30 (the card's own).
        for p in [5, 9, 20, 30] {
            parts.written.set(at(p), 1);
        }
        // Announced, not written: part 40.
        parts.announced.set(at(40), PART);
        let layout = Layout {
            cards: vec![(at(30), at(31))],
            transient: (at(16), at(24)),
            regions: vec![Region { name: "pool", from: at(4), to: at(8) }],
        };
        let (missed, extra) = compare(&parts, &layout, |_| true);
        assert_eq!(missed, vec![("pool", 1), ("elsewhere", 1)]);
        assert_eq!(extra, 1);
        // Parts not kept up to date are not compared.
        let (missed, extra) = compare(&parts, &layout, |a| a < at(8));
        assert_eq!((missed, extra), (vec![("pool", 1)], 0));
        assert_eq!(parts.announced.take_runs(start, 64 * PART), vec![(at(0), at(2)), (at(40), at(41))]);
        assert_eq!(parts.announced.take_runs(start, 64 * PART), vec![]);
    }
}
