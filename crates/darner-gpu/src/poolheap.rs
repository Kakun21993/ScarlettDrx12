//! The title's alias pool as memory the card owns (`DARNER_POOL_OWNED=1`; off by default).
//!
//! Design from CNF-Larp (recklessfish, GPL-3.0-or-later), `crates/larp-gpu/src/regions.rs`
//! (`POOL`, `own`, `owned`) and `crates/larp-gpu/src/shadow.rs` (`owned_copy`); the code here
//! is new.
//!
//! The title keeps its render targets, pass-written textures and pass-lifetime buffers in one
//! reservation: few physical pages under many addresses, resources whose passes do not overlap
//! sharing pages. Its own code neither reads nor writes those bytes. Mirrored like other title
//! memory, every landing of the card's writes into one resource's range marked the pages of
//! every other copy showing them as written, and the next refresh of each read them again.
//!
//! With the switch, a buffer wholly inside the pool gets a host copy in card memory with no CPU
//! side (`crate::shadow`, `Shadow::owned`): made zeroed, never refreshed from title memory, and
//! what the card writes to it is never landed or fetched. Title memory there goes stale; the
//! CPU reads of it that remain are counted here ([`read`], [`left_to_cpu`]), also with the
//! switch off, so one run without it shows the readers.
//!
//! How the title reserves the pool: `XMemVirtualAlloc(0, size, MEM_RESERVE | 64 KiB pages,
//! 0x23, 0x2404)`, the only call with these three arguments ([`POOL`]). One pool at a time: a new
//! reservation of it replaces the last ([`reserved_by_title`]).
//!
//! Textures and render targets are not affected: only buffer copies are made owned.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};

/// The pool's `XMemVirtualAlloc` arguments: allocation kind, flags, protection.
pub const POOL: (u32, u64, u32) = (0x2040_2000, 0x23, 0x2404);

/// Whether buffers in the pool get owned copies (`DARNER_POOL_OWNED`, on unless `0`, read once).
pub fn on() -> bool {
    crate::toggled!("DARNER_POOL_OWNED")
}

/// The pool's current reservation, `[start, end)`; empty when there is none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Pool {
    start: u64,
    end: u64,
}

impl Pool {
    /// A reservation the title made at `[at, at + len)`: the pool's replaces the current one; one
    /// of ours over the current pool means the pool was given back. Whether the pool changed.
    fn reserve(&mut self, at: u64, len: u64, pool: bool) -> bool {
        let end = at.saturating_add(len);
        if pool {
            let new = Pool { start: at, end };
            let changed = *self != new;
            *self = new;
            return changed;
        }
        if self.end > self.start && at < self.end && end > self.start {
            *self = Pool::default();
            return true;
        }
        false
    }

    /// The reservation at `base` was released. Whether the pool went with it: only a release at
    /// its start (a part of it released alone leaves the rest the pool's).
    fn free(&mut self, base: u64) -> bool {
        if self.end > self.start && base == self.start {
            *self = Pool::default();
            return true;
        }
        false
    }

    /// Whether all of `[at, at + len)` (`len` 0: the byte at `at`) lies in the pool.
    fn holds(&self, at: u64, len: u64) -> bool {
        at >= self.start && at.saturating_add(len.max(1)) <= self.end
    }

    /// How many bytes of `[at, at + len)` lie in the pool.
    fn inside(&self, at: u64, len: u64) -> u64 {
        self.end.min(at.saturating_add(len)).saturating_sub(self.start.max(at))
    }
}

/// The pool, changed under this lock; read lock-free from [`START`] and [`END`] (set after it:
/// the end cleared first, so a reader in between sees no pool or the old one's start).
static POOL_NOW: RwLock<Pool> = RwLock::new(Pool { start: 0, end: 0 });
static START: AtomicU64 = AtomicU64::new(0);
static END: AtomicU64 = AtomicU64::new(0);
/// Whether a pool is reserved now: the one load every test makes while there is none.
static ANY: AtomicBool = AtomicBool::new(false);
/// Whether the title ever reserved one (the frame line says nothing before).
static EVER: AtomicBool = AtomicBool::new(false);

fn pool() -> Pool {
    Pool { start: START.load(Relaxed), end: END.load(Relaxed) }
}

/// Publishes `now` to the lock-free readers (under [`POOL_NOW`]'s write lock).
fn publish(now: &Pool) {
    END.store(0, Relaxed);
    START.store(now.start, Relaxed);
    END.store(now.end, Relaxed);
    ANY.store(now.end > now.start, Relaxed);
}

/// `XMemVirtualAlloc` made `[at, at + len)` with these arguments; `title_placed`: at an address
/// the title chose.
pub fn reserved_by_title(at: usize, len: usize, kind: u32, flags: u64, protect: u32, title_placed: bool) {
    let is_pool = (kind, flags, protect) == POOL;
    // A reservation the title placed itself lies inside one of its own: not a release of the pool.
    if title_placed && !is_pool {
        return;
    }
    if !is_pool && !ANY.load(Relaxed) {
        return;
    }
    let mut now = POOL_NOW.write().unwrap_or_else(|e| e.into_inner());
    if now.reserve(at as u64, len as u64, is_pool) {
        publish(&now);
        if is_pool {
            EVER.store(true, Relaxed);
            tracing::info!(
                base = format_args!("{at:#x}"),
                mb = len >> 20,
                owned = on(),
                "the title's alias pool is reserved (DARNER_POOL_OWNED: its buffers' host copies are the card's own when on)"
            );
        }
    }
}

/// The title released the reservation at `base`.
pub fn freed(base: usize) {
    if !ANY.load(Relaxed) {
        return;
    }
    let mut now = POOL_NOW.write().unwrap_or_else(|e| e.into_inner());
    if now.free(base as u64) {
        publish(&now);
    }
}

/// Whether all of `[at, at + len)` lies in the alias pool now.
#[inline]
pub fn holds(at: u64, len: u64) -> bool {
    ANY.load(Relaxed) && pool().holds(at, len)
}

/// Whether a host copy of `[at, at + len)` is to be the card's own ([`on`] and [`holds`]).
#[inline]
pub(crate) fn owns(at: u64, len: u64) -> bool {
    on() && holds(at, len)
}

/// Host copies in the pool now (count, bytes), and of them owned ones.
static COPIES: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static OWNED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

fn count(of: &[AtomicU64; 2], len: u64, made: bool) {
    if made {
        of[0].fetch_add(1, Relaxed);
        of[1].fetch_add(len, Relaxed);
    } else {
        of[0].fetch_sub(1, Relaxed);
        of[1].fetch_sub(len, Relaxed);
    }
}

/// A host copy of `len` bytes in the pool was made (`made`) or let go.
pub(crate) fn copy_made(len: u64, made: bool) {
    count(&COPIES, len, made);
}

/// An owned copy of `len` bytes was made (`made`) or let go.
pub(crate) fn owned_made(len: u64, made: bool) {
    count(&OWNED, len, made);
}

/// Since the last line: refreshes of owned copies left out (asks, bytes asked); bytes refreshed
/// into other copies in the pool (calls, bytes copied); writes declared for copies in the pool
/// (calls, bytes; left out for owned ones); bytes landed into pool memory (calls, bytes).
static STATS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
const ASKED: usize = 0;
const REFRESHED: usize = 2;
const DECLARED: usize = 4;
const LANDED: usize = 6;

fn add(at: usize, bytes: u64) {
    STATS[at].fetch_add(1, Relaxed);
    STATS[at + 1].fetch_add(bytes, Relaxed);
}

/// A refresh of an owned copy, `len` bytes asked, left out.
pub(crate) fn refresh_left_out(len: u64) {
    add(ASKED, len);
}

/// A refresh of a copy in the pool (not owned) copied `bytes`.
pub(crate) fn refreshed(bytes: u64) {
    if bytes != 0 {
        add(REFRESHED, bytes);
    }
}

/// Shaders or card copies were declared to write `len` bytes of a copy in the pool.
pub(crate) fn declared(len: u64) {
    add(DECLARED, len);
}

/// A landing wrote `bytes` of the card's writes into title memory of a copy in the pool.
pub(crate) fn landed(bytes: u64) {
    if bytes != 0 {
        add(LANDED, bytes);
    }
}

/// Reads of pool memory by Darner's CPU, by the source line that asked: slots claimed by a
/// compare-exchange on the location's address, never freed (as `crate::rebar_pool`'s).
const SITES: usize = 64;
static SITE_KEY: [AtomicUsize; SITES] = [const { AtomicUsize::new(0) }; SITES];
static SITE_STATS: [[AtomicU64; 2]; SITES] = [const { [const { AtomicU64::new(0) }; 2] }; SITES];
static READS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Darner's CPU read `len` bytes at `at` (`crate::host::copy_mapped`), for `site`: counted if
/// any of it is in the pool.
#[inline]
pub(crate) fn read(at: usize, len: usize, site: &'static std::panic::Location<'static>) {
    if !ANY.load(Relaxed) {
        return;
    }
    let bytes = pool().inside(at as u64, len as u64);
    if bytes == 0 {
        return;
    }
    READS[0].fetch_add(1, Relaxed);
    READS[1].fetch_add(bytes, Relaxed);
    let key = site as *const _ as usize;
    let first = (key >> 3) % SITES;
    for k in 0..SITES {
        let i = (first + k) % SITES;
        let now = SITE_KEY[i].load(Relaxed);
        if now == key || now == 0 && SITE_KEY[i].compare_exchange(0, key, Relaxed, Relaxed).map_or_else(|v| v == key, |_| true) {
            SITE_STATS[i][0].fetch_add(1, Relaxed);
            SITE_STATS[i][1].fetch_add(bytes, Relaxed);
            return;
        }
    }
}

/// The sites that read most since the last line, by bytes.
fn top_sites(frames: f64, most: usize) -> String {
    let mut rows: Vec<(u64, u64, String)> = (0..SITES)
        .filter_map(|i| {
            let key = SITE_KEY[i].load(Relaxed);
            let calls = SITE_STATS[i][0].swap(0, Relaxed);
            let bytes = SITE_STATS[i][1].swap(0, Relaxed);
            // SAFETY: keys are addresses of `&'static Location`s stored by `read`.
            let site = (key != 0 && bytes != 0).then(|| unsafe { &*(key as *const std::panic::Location<'static>) })?;
            Some((bytes, calls, format!("{}:{}", site.file().rsplit(['\\', '/']).next().unwrap_or(""), site.line())))
        })
        .collect();
    rows.sort_by(|a, b| b.0.cmp(&a.0));
    rows.iter()
        .take(most)
        .map(|(b, c, s)| format!("{s} {:.1} calls {:.1} KB", *c as f64 / frames, *b as f64 / frames / 1024.0))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Title copies and fills whose source is an owned copy and that steps on the card left to the
/// CPU, by why, since the last line.
static LEFT: Mutex<Vec<(&'static str, u64)>> = Mutex::new(Vec::new());

/// `n` steps reading an owned copy were left to the CPU, for `why`.
pub(crate) fn left_to_cpu(why: &'static str, n: u64) {
    if n == 0 {
        return;
    }
    let mut left = LEFT.lock().unwrap_or_else(|e| e.into_inner());
    match left.iter_mut().find(|(w, _)| *w == why) {
        Some((_, count)) => *count += n,
        None => left.push((why, n)),
    }
}

/// The frame line, once a second (called before submissions, beside `crate::page_backing::tick`).
pub(crate) fn tick() {
    static LAST: Mutex<Option<(u64, Instant)>> = Mutex::new(None);
    if !EVER.load(Relaxed) {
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
    let p = pool();
    let mb = |b: u64| b as f64 / f64::from(1 << 20);
    let s: Vec<u64> = STATS.iter().map(|s| s.swap(0, Relaxed)).collect();
    let per = |i: usize| s[i] as f64 / frames;
    let reads = (READS[0].swap(0, Relaxed) as f64 / frames, READS[1].swap(0, Relaxed) as f64 / frames / 1024.0);
    let left: Vec<String> = std::mem::take(&mut *LEFT.lock().unwrap_or_else(|e| e.into_inner()))
        .into_iter()
        .map(|(why, n)| format!("{:.1} {why}", n as f64 / frames))
        .collect();
    tracing::info!(
        "alias pool (DARNER_POOL_OWNED={}): {:.0} MB at {:#x}; host copies in it {} ({:.1} MB), owned copies {} ({:.1} MB); per frame: \
         refreshes left out {:.1} ({:.2} MB asked), refreshes of other copies in it {:.1} ({:.2} MB copied), \
         writes declared {:.1} ({:.2} MB; landings left out for owned copies), landed into it {:.1} ({:.2} MB), \
         CPU reads of pool memory {:.1} ({:.1} KB) [{}], copies left to the CPU that read an owned copy [{}]",
        u8::from(on()),
        mb(p.end - p.start),
        p.start,
        COPIES[0].load(Relaxed),
        mb(COPIES[1].load(Relaxed)),
        OWNED[0].load(Relaxed),
        mb(OWNED[1].load(Relaxed)),
        per(ASKED),
        mb(s[ASKED + 1]) / frames,
        per(REFRESHED),
        mb(s[REFRESHED + 1]) / frames,
        per(DECLARED),
        mb(s[DECLARED + 1]) / frames,
        per(LANDED),
        mb(s[LANDED + 1]) / frames,
        reads.0,
        reads.1,
        top_sites(frames, 4),
        left.join(", "),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_pool_reservation_replaces_the_last() {
        let mut p = Pool::default();
        assert!(!p.holds(0x1000, 16));
        assert!(p.reserve(0x10_0000, 0x10_0000, true));
        assert!(p.holds(0x10_0000, 0x10_0000));
        assert!(p.holds(0x18_0000, 0));
        assert!(!p.holds(0xF_FFFF, 2));
        assert!(!p.holds(0x1F_FFFF, 2));
        assert!(p.reserve(0x40_0000, 0x1000, true));
        assert!(!p.holds(0x10_0000, 16));
        assert!(p.holds(0x40_0000, 0x1000));
        assert!(!p.reserve(0x40_0000, 0x1000, true), "the same reservation again changes nothing");
    }

    #[test]
    fn a_release_or_a_reservation_over_it_ends_the_pool() {
        let mut p = Pool::default();
        p.reserve(0x10_0000, 0x10_0000, true);
        assert!(!p.free(0x30_0000), "another reservation's release");
        assert!(!p.free(0x18_0000), "a part of it released alone");
        assert!(p.free(0x10_0000));
        assert!(!p.holds(0x10_0000, 1));
        p.reserve(0x10_0000, 0x10_0000, true);
        assert!(!p.reserve(0x20_0000, 0x1000, false), "beside it");
        assert!(p.reserve(0x1F_0000, 0x2_0000, false), "over its end");
        assert!(!p.holds(0x10_0000, 1));
    }

    #[test]
    fn bytes_inside_are_cut_to_the_pool() {
        let mut p = Pool::default();
        assert_eq!(p.inside(0, 100), 0);
        p.reserve(0x1000, 0x1000, true);
        assert_eq!(p.inside(0x800, 0x1000), 0x800);
        assert_eq!(p.inside(0x1800, 0x1000), 0x800);
        assert_eq!(p.inside(0x1100, 0x10), 0x10);
        assert_eq!(p.inside(0x2000, 0x10), 0);
    }
}
