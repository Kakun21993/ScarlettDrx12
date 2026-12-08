//! Windows of title memory outside buffers kept current only where something named them
//! (`DARNER_WINDOW_USED=1`; off by default, read once).
//!
//! A window covers whatever lies in its few MiB: buffers the card reads and the title's own CPU
//! data beside them. Its refreshes are spans (a submission's ranges of a copy, first byte to
//! last), so what was told written anywhere between them was copied too. Here each window keeps
//! the ranges any reader or writer named ([`crate::shadow::Shadow::name_used`]: every
//! `Shadow::refresh`, the heap pass's kept slot ranges one by one, declared shader writes; not
//! the heap pass's refresh spans, which reach across other data between buffers), merged in 64-byte
//! grains; it only grows while the window lives. A refresh copies only the parts of its span in
//! that set. A range named for the first time has its pages' notes cleared, so the next refresh
//! takes it whole whatever the write tracking said ([`Used::take_fresh`]).
//!
//! `DARNER_WINDOW_USED=check` copies as without the switch, and checks two frames later that every
//! window a lookup gave out (`crate::shadow::find`, `find_any`, `find_root_cbv`) was named over the
//! range asked for, counting misses by the caller: a reader that does not name what it reads.
//!
//! Locks: the set's lock is a leaf (nothing is taken under it, no memory read beside the set).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::{Duration, Instant};

use crate::shadow::Shadow;

/// The grain ranges are noted in.
const GRAIN: u64 = 64;

/// What `DARNER_WINDOW_USED` asks for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Mode {
    Off,
    /// Refreshes copy only named ranges.
    On,
    /// As off, with the sets kept and lookups checked against them.
    Check,
}

/// `DARNER_WINDOW_USED`, read once: `1` on, `check`, else off.
pub(crate) fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("DARNER_WINDOW_USED").as_deref().map(str::trim) {
        Ok("1") => Mode::On,
        Ok("check") => Mode::Check,
        _ => Mode::Off,
    })
}

/// Whether refreshes of windows copy only named ranges.
pub(crate) fn on() -> bool {
    mode() == Mode::On
}

/// Whether windows keep their named ranges (on or check).
pub(crate) fn kept() -> bool {
    mode() != Mode::Off
}

/// Sorted ranges of offsets, apart (touching ones are merged).
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub(crate) struct RangeSet(Vec<(u64, u64)>);

impl RangeSet {
    /// Whether all of `[a, b)` is in the set.
    pub(crate) fn contains(&self, a: u64, b: u64) -> bool {
        if a >= b {
            return true;
        }
        let i = self.0.partition_point(|r| r.1 <= a);
        self.0.get(i).is_some_and(|r| r.0 <= a && b <= r.1)
    }

    /// Adds `[a, b)`; the parts that were not in the set go to `new`.
    pub(crate) fn insert(&mut self, a: u64, b: u64, new: &mut Vec<(u64, u64)>) {
        if a >= b {
            return;
        }
        // The ranges that meet or touch `[a, b)`: `lo..hi`.
        let lo = self.0.partition_point(|r| r.1 < a);
        let hi = self.0.partition_point(|r| r.0 <= b);
        let mut at = a;
        for r in &self.0[lo..hi] {
            if r.0 > at {
                new.push((at, r.0.min(b)));
            }
            at = at.max(r.1);
        }
        if at < b {
            new.push((at, b));
        }
        let (from, to) = match &self.0[lo..hi] {
            [] => (a, b),
            met => (met[0].0.min(a), met[met.len() - 1].1.max(b)),
        };
        self.0.splice(lo..hi, [(from, to)]);
    }

    /// The parts of `[a, b)` in the set, in order, added to `out`.
    pub(crate) fn pieces(&self, a: u64, b: u64, out: &mut Vec<(u64, u64)>) {
        let lo = self.0.partition_point(|r| r.1 <= a);
        for r in &self.0[lo..] {
            if r.0 >= b {
                break;
            }
            out.push((r.0.max(a), r.1.min(b)));
        }
    }

    /// Ranges and bytes.
    pub(crate) fn sums(&self) -> (u64, u64) {
        (self.0.len() as u64, self.0.iter().map(|r| r.1 - r.0).sum())
    }
}

/// The named ranges of one window, as offsets from its start.
#[derive(Default)]
pub(crate) struct Used {
    /// The last range found in the set, `from << 32 | to` (0: none): the set only grows, so it
    /// stays in it. Only for windows under 4 GiB.
    hint: AtomicU64,
    inner: RwLock<Inner>,
    /// Mirror of `!inner.fresh.is_empty()`.
    fresh_any: AtomicBool,
}

#[derive(Default)]
struct Inner {
    set: RangeSet,
    /// Parts named for the first time whose pages' notes are not yet cleared.
    fresh: Vec<(u64, u64)>,
}

impl Used {
    /// Notes `[from, to)` (offsets, the window `len` long) named, rounded out to 64 bytes. With
    /// `fresh`, parts new to the set are kept for [`Used::take_fresh`].
    pub(crate) fn note(&self, from: u64, to: u64, len: u64, fresh: bool) {
        let a = from / GRAIN * GRAIN;
        let b = to.next_multiple_of(GRAIN).min(len);
        if a >= b {
            return;
        }
        let small = len <= u64::from(u32::MAX);
        if small {
            let h = self.hint.load(Relaxed);
            if h != 0 && h >> 32 <= a && b <= h & 0xffff_ffff {
                return;
            }
        }
        {
            let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
            let i = inner.set.0.partition_point(|r| r.1 <= a);
            if let Some(&(x, y)) = inner.set.0.get(i).filter(|r| r.0 <= a && b <= r.1) {
                if small {
                    self.hint.store(x << 32 | y, Relaxed);
                }
                return;
            }
        }
        let mut new = Vec::new();
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        inner.set.insert(a, b, &mut new);
        if new.is_empty() {
            return;
        }
        FIRST[0].fetch_add(new.len() as u64, Relaxed);
        FIRST[1].fetch_add(new.iter().map(|r| r.1 - r.0).sum(), Relaxed);
        if fresh {
            inner.fresh.extend_from_slice(&new);
            self.fresh_any.store(true, Relaxed);
        }
    }

    /// Whether all of `[from, to)` (offsets) is named.
    pub(crate) fn covers(&self, from: u64, to: u64) -> bool {
        self.inner.read().unwrap_or_else(|e| e.into_inner()).set.contains(from / GRAIN * GRAIN, to)
    }

    /// Whether parts named for the first time wait for [`Used::take_fresh`].
    pub(crate) fn has_fresh(&self) -> bool {
        self.fresh_any.load(Relaxed)
    }

    /// The parts named for the first time since the last call.
    pub(crate) fn take_fresh(&self) -> Vec<(u64, u64)> {
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        self.fresh_any.store(false, Relaxed);
        std::mem::take(&mut inner.fresh)
    }

    /// The named parts of `[from, to)` (offsets).
    pub(crate) fn pieces(&self, from: u64, to: u64) -> Vec<(u64, u64)> {
        let mut out = Vec::new();
        self.inner.read().unwrap_or_else(|e| e.into_inner()).set.pieces(from, to, &mut out);
        out
    }

    /// Named ranges and bytes.
    pub(crate) fn sums(&self) -> (u64, u64) {
        self.inner.read().unwrap_or_else(|e| e.into_inner()).set.sums()
    }
}

/// First namings since the last line: parts, bytes.
static FIRST: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Who names a range, for the line (set on the naming thread by [`naming`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Namer {
    /// Buffer views of descriptor tables.
    Table,
    /// Vertex, index and indirect argument buffers.
    Vertex,
    /// The heap pass's kept slot ranges, one by one.
    Heap,
    /// Root views without a length, to the window's end.
    RootEnd,
    /// Card copies and fills.
    Copy,
    /// Declared shader writes.
    Write,
    Other,
}

const NAMERS: usize = 7;
const NAMER_NAMES: [&str; NAMERS] = [
    "table views",
    "vertex/index/indirect",
    "heap pass ranges",
    "root views to the end",
    "card copies and fills",
    "declared writes",
    "other",
];

thread_local! {
    static NAMER: std::cell::Cell<Namer> = const { std::cell::Cell::new(Namer::Other) };
}

/// While held, namings on this thread count as its namer's; the one before comes back on drop.
pub(crate) struct Naming(Namer);

impl Drop for Naming {
    fn drop(&mut self) {
        NAMER.with(|n| n.set(self.0));
    }
}

/// Namings on this thread count as `namer`'s while the result is held (nothing when off).
pub(crate) fn naming(namer: Namer) -> Option<Naming> {
    kept().then(|| Naming(NAMER.with(|n| n.replace(namer))))
}

/// Namings and bytes named per namer since the last line, apart by cache line.
#[repr(align(64))]
struct ByNamer([AtomicU64; 2]);
static BY_NAMER: [ByNamer; NAMERS] = [const { ByNamer([const { AtomicU64::new(0) }; 2]) }; NAMERS];

/// Counts a naming of `bytes` for this thread's namer.
pub(crate) fn named(bytes: u64) {
    let c = &BY_NAMER[NAMER.with(std::cell::Cell::get) as usize].0;
    c[0].fetch_add(1, Relaxed);
    c[1].fetch_add(bytes, Relaxed);
}

/// Refreshes of windows since the last line: refreshes, span bytes, of them named, bytes copied.
static REFRESH: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Counts a window's refresh: its span's bytes, the named part, bytes copied.
pub(crate) fn refreshed(span: u64, named: u64, copied: u64) {
    REFRESH[0].fetch_add(1, Relaxed);
    REFRESH[1].fetch_add(span, Relaxed);
    REFRESH[2].fetch_add(named, Relaxed);
    REFRESH[3].fetch_add(copied, Relaxed);
}

/// A lookup to check: the window, the range, who asked, the frame.
type Ask = (Weak<Shadow>, u64, u64, &'static std::panic::Location<'static>, u64);

/// Lookups waiting for their check (`check` only).
static ASKS: Mutex<Vec<Ask>> = Mutex::new(Vec::new());
/// Asks held at most; more are counted, not checked.
const ASKS_MOST: usize = 1 << 20;
/// Asks not checked (over [`ASKS_MOST`]), asks checked, misses.
static CHECKED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
/// Misses by caller, since the start.
static MISSES: Mutex<Option<HashMap<&'static std::panic::Location<'static>, u64>>> = Mutex::new(None);

/// `check`: a lookup gave out `shadow` (a window) for `[address, address + len)`.
pub(crate) fn asked(shadow: &Arc<Shadow>, address: u64, len: u64, caller: &'static std::panic::Location<'static>) {
    let mut asks = ASKS.lock().unwrap_or_else(|e| e.into_inner());
    if asks.len() >= ASKS_MOST {
        CHECKED[0].fetch_add(1, Relaxed);
        return;
    }
    asks.push((Arc::downgrade(shadow), address, len, caller, crate::frame::current()));
}

/// Checks the asks of frames at least two back.
fn check_asks() {
    let now = crate::frame::current();
    let due: Vec<Ask> = {
        let mut asks = ASKS.lock().unwrap_or_else(|e| e.into_inner());
        let (due, keep): (Vec<Ask>, Vec<Ask>) = std::mem::take(&mut *asks).into_iter().partition(|a| a.4 + 2 <= now);
        *asks = keep;
        due
    };
    let mut misses = Vec::new();
    for (shadow, address, len, caller, _) in due {
        let Some(shadow) = shadow.upgrade() else { continue };
        CHECKED[1].fetch_add(1, Relaxed);
        if !shadow.used_covers(address, len) {
            misses.push(caller);
        }
    }
    if !misses.is_empty() {
        CHECKED[2].fetch_add(misses.len() as u64, Relaxed);
        let mut map = MISSES.lock().unwrap_or_else(|e| e.into_inner());
        let map = map.get_or_insert_with(HashMap::new);
        for caller in misses {
            *map.entry(caller).or_insert(0) += 1;
        }
    }
}

/// The line, once a second (called before submissions, beside `crate::page_backing::tick`).
pub(crate) fn tick() {
    static LAST: Mutex<Option<(u64, Instant)>> = Mutex::new(None);
    let mode = mode();
    if mode == Mode::Off {
        return;
    }
    let frame = crate::frame::current();
    let now = Instant::now();
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let (since, at) = last.get_or_insert((frame, now));
    if now.duration_since(*at) < Duration::from_secs(1) {
        return;
    }
    let frames = frame.saturating_sub(*since).max(1) as f64;
    *since = frame;
    *at = now;
    drop(last);
    if mode == Mode::Check {
        check_asks();
    }
    let mb = |b: u64| b as f64 / f64::from(1 << 20);
    let [windows, bytes, named_windows, ranges, named] = crate::shadow::used_census();
    let first = FIRST.each_ref().map(|c| c.swap(0, Relaxed));
    let r = REFRESH.each_ref().map(|c| c.swap(0, Relaxed));
    let per = |n: u64| n as f64 / frames;
    let misses = {
        let map = MISSES.lock().unwrap_or_else(|e| e.into_inner());
        let mut by: Vec<_> = map.iter().flatten().map(|(c, n)| (*n, format!("{}:{}", c.file(), c.line()))).collect();
        by.sort_unstable_by(|a, b| b.0.cmp(&a.0));
        by.truncate(8);
        by.into_iter().map(|(n, at)| format!("{at} {n}")).collect::<Vec<_>>().join(", ")
    };
    let namers = BY_NAMER
        .iter()
        .zip(NAMER_NAMES)
        .map(|(c, name)| {
            let (n, b) = (c.0[0].swap(0, Relaxed), c.0[1].swap(0, Relaxed));
            format!("{name} {:.1} ({:.2} MB)", per(n), mb(b) / frames)
        })
        .collect::<Vec<_>>()
        .join(", ");
    tracing::info!(
        "windows (DARNER_WINDOW_USED={}): {windows} windows ({:.1} MB), {named_windows} with named ranges, used ranges {ranges} ({:.2} MB named); \
         per frame: refreshes {:.1}, spans {:.2} MB, of them named {:.2} MB, outside {:.2} MB ({}), copied {:.2} MB, \
         first namings {:.1} ({:.3} MB{}), namings by namer [{}]; lookups checked {} (not checked {}), outside the named ranges {} [{}]",
        match mode {
            Mode::On => "1",
            _ => "check",
        },
        mb(bytes),
        mb(named),
        per(r[0]),
        mb(r[1]) / frames,
        mb(r[2]) / frames,
        mb(r[1].saturating_sub(r[2])) / frames,
        if mode == Mode::On { "skipped" } else { "would be skipped" },
        mb(r[3]) / frames,
        per(first[0]),
        mb(first[1]) / frames,
        if mode == Mode::On { ", taken whole" } else { "" },
        namers,
        CHECKED[1].load(Relaxed),
        CHECKED[0].load(Relaxed),
        CHECKED[2].load(Relaxed),
        misses,
    );
}

#[cfg(test)]
mod tests {
    use super::{RangeSet, Used};

    fn set(ranges: &[(u64, u64)]) -> RangeSet {
        let mut s = RangeSet::default();
        for &(a, b) in ranges {
            s.insert(a, b, &mut Vec::new());
        }
        s
    }

    #[test]
    fn range_set_merges_and_grows() {
        let mut s = RangeSet::default();
        let mut new = Vec::new();
        s.insert(100, 200, &mut new);
        assert_eq!(new, [(100, 200)]);
        new.clear();
        s.insert(300, 400, &mut new);
        assert_eq!(new, [(300, 400)]);
        assert_eq!(s.0, [(100, 200), (300, 400)]);
        // Inside: nothing new.
        new.clear();
        s.insert(120, 180, &mut new);
        assert!(new.is_empty());
        // Across both and beyond: the gaps and ends are new, one range left.
        new.clear();
        s.insert(50, 450, &mut new);
        assert_eq!(new, [(50, 100), (200, 300), (400, 450)]);
        assert_eq!(s.0, [(50, 450)]);
        // Touching is merged.
        new.clear();
        s.insert(450, 500, &mut new);
        assert_eq!(new, [(450, 500)]);
        assert_eq!(s.0, [(50, 500)]);
        new.clear();
        s.insert(0, 50, &mut new);
        assert_eq!(s.0, [(0, 500)]);
        assert_eq!(s.sums(), (1, 500));
    }

    #[test]
    fn range_set_contains_and_intersects() {
        let s = set(&[(100, 200), (300, 400)]);
        assert!(s.contains(100, 200));
        assert!(s.contains(150, 160));
        assert!(!s.contains(150, 250));
        assert!(!s.contains(0, 10));
        assert!(!s.contains(250, 260));
        assert!(s.contains(5, 5));
        let mut out = Vec::new();
        s.pieces(0, 1000, &mut out);
        assert_eq!(out, [(100, 200), (300, 400)]);
        out.clear();
        s.pieces(150, 350, &mut out);
        assert_eq!(out, [(150, 200), (300, 350)]);
        out.clear();
        s.pieces(200, 300, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn used_rounds_out_and_keeps_first_namings() {
        let used = Used::default();
        used.note(70, 130, 4096, true);
        assert!(used.covers(64, 192));
        assert!(used.has_fresh());
        assert_eq!(used.take_fresh(), [(64, 192)]);
        assert!(!used.has_fresh());
        // Named again (also through the hint): nothing new.
        used.note(64, 192, 4096, true);
        used.note(100, 120, 4096, true);
        assert!(!used.has_fresh());
        // Grown: only the new part is fresh.
        used.note(100, 300, 4096, true);
        assert_eq!(used.take_fresh(), [(192, 320)]);
        // Cut to the window.
        used.note(4000, 5000, 4096, false);
        assert!(!used.has_fresh());
        assert_eq!(used.pieces(0, 8192), [(64, 320), (3968, 4096)]);
    }
}
